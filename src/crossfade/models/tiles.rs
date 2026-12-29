use onnx_protobuf::{attribute_proto::AttributeType, AttributeProto, GraphProto, NodeProto};
use std::collections::{HashMap, HashSet};

const PARTS: usize = 8;

fn region(nodes: &[NodeProto]) -> Option<(usize, i64)> {
    let first = nodes.first()?;
    if let [a, b, c, ..] = nodes {
        if a.op_type == "MatMul"
            && b.op_type == "Softmax"
            && c.op_type == "MatMul"
            && a.name.starts_with("/crosstransformer/")
            && a.input.len() == 2
            && a.output.len() == 1
            && b.input == a.output
            && b.output.len() == 1
            && c.input.len() == 2
            && c.input[0] == b.output[0]
            && c.output.len() == 1
            && b.attribute.iter().any(|v| v.name == "axis" && v.i == -1)
        {
            return Some((3, 2));
        }
    }
    let layer = first.name.strip_suffix("/dconv/layers.0/layers.0.0/Conv")?;
    if !matches!(
        layer,
        "/encoder.0" | "/encoder.1" | "/encoder.2" | "/decoder.1" | "/decoder.2" | "/decoder.3"
    ) || first.op_type != "Conv"
        || first.input.is_empty()
    {
        return None;
    }
    let prefix = format!("{layer}/dconv/");
    let end = format!("{prefix}Add_1");
    let last = nodes
        .iter()
        .take_while(|n| n.name.starts_with(&prefix))
        .position(|n| n.name == end && n.op_type == "Add" && n.output.len() == 1)?;
    Some((last + 1, 0))
}

fn closed(graph: &GraphProto, start: usize, len: usize) -> bool {
    let internal: HashSet<_> = graph.node[start..start + len - 1]
        .iter()
        .flat_map(|node| &node.output)
        .collect();
    !graph.output.iter().any(|out| internal.contains(&out.name))
        && !graph.node[start + len..]
            .iter()
            .flat_map(|node| &node.input)
            .any(|input| internal.contains(input))
}

fn junction(
    op: &str,
    name: String,
    axis: i64,
    input: Vec<String>,
    output: Vec<String>,
) -> NodeProto {
    NodeProto {
        op_type: op.into(),
        name,
        input,
        output,
        attribute: vec![AttributeProto {
            name: "axis".into(),
            i: axis,
            type_: AttributeType::INT.into(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn append(out: &mut Vec<NodeProto>, block: &[NodeProto], axis: i64) {
    let source = &block[0].input[0];
    let last = &block[block.len() - 1];
    let dest = &last.output[0];
    let slices: Vec<_> = (0..PARTS)
        .map(|p| format!("{}_input_{p}", last.name))
        .collect();
    out.push(junction(
        "Split",
        format!("{}_split", last.name),
        axis,
        vec![source.clone()],
        slices.clone(),
    ));
    let mut outputs = Vec::with_capacity(PARTS);
    for (p, slice) in slices.into_iter().enumerate() {
        let mut names = HashMap::from([(source, slice)]);
        for original in block {
            let mut node = original.clone();
            node.name = format!("{}_{p}", node.name);
            for input in &mut node.input {
                if let Some(replacement) = names.get(input) {
                    input.clone_from(replacement);
                }
            }
            for (old, next) in original.output.iter().zip(&mut node.output) {
                if !old.is_empty() {
                    *next = format!("{old}_part_{p}");
                    names.insert(old, next.clone());
                }
            }
            out.push(node);
        }
        outputs.push(names[dest].clone());
    }
    out.push(junction(
        "Concat",
        format!("{}_join", last.name),
        axis,
        outputs,
        vec![dest.clone()],
    ));
}

pub(super) fn tile(graph: &mut GraphProto) {
    let mut blocks = Vec::new();
    let mut at = 0;
    while at < graph.node.len() {
        if let Some((len, axis)) =
            region(&graph.node[at..]).filter(|&(len, _)| closed(graph, at, len))
        {
            blocks.push((at, len, axis));
            at += len;
        } else {
            at += 1;
        }
    }
    for (start, len, axis) in blocks.into_iter().rev() {
        let mut replacement = Vec::with_capacity(PARTS * len + 2);
        append(&mut replacement, &graph.node[start..start + len], axis);
        graph.node.splice(start..start + len, replacement);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(op: &str, name: &str, inputs: &[&str], output: &str) -> NodeProto {
        NodeProto {
            op_type: op.into(),
            name: name.into(),
            input: inputs.iter().map(|s| s.to_string()).collect(),
            output: vec![output.into()],
            ..Default::default()
        }
    }

    fn attention(axis: i64) -> GraphProto {
        GraphProto {
            node: vec![
                node("MatMul", "/crosstransformer/qk", &["q", "k"], "logits"),
                junction(
                    "Softmax",
                    "softmax".into(),
                    axis,
                    vec!["logits".into()],
                    vec!["weights".into()],
                ),
                node("MatMul", "value", &["weights", "v"], "context"),
                node("Transpose", "out", &["context"], "next"),
            ],
            ..Default::default()
        }
    }

    #[test]
    fn each_query_keeps_all_keys_and_values_in_order() {
        let mut graph = attention(-1);
        tile(&mut graph);
        let split = &graph.node[0];
        let join = &graph.node[graph.node.len() - 2];
        assert_eq!(split.op_type, "Split");
        assert_eq!(split.attribute[0].i, 2);
        assert_eq!(split.input, ["q"]);
        assert_eq!(split.output.len(), PARTS);
        assert_eq!(join.op_type, "Concat");
        assert_eq!(join.attribute[0].i, 2);
        assert_eq!(join.output, ["context"]);
        assert_eq!(graph.node.last().unwrap().input, join.output);
        for i in 0..PARTS {
            let at = 1 + i * 3;
            assert_eq!(graph.node[at].input, [split.output[i].as_str(), "k"]);
            assert_eq!(graph.node[at + 1].input, graph.node[at].output);
            assert_eq!(graph.node[at + 1].attribute[0].i, -1);
            assert_eq!(
                graph.node[at + 2].input,
                [graph.node[at + 1].output[0].as_str(), "v"]
            );
            assert_eq!(join.input[i], graph.node[at + 2].output[0]);
        }
    }

    #[test]
    fn shared_intermediate_and_wrong_normalization_axis_remain_untouched() {
        let mut shared = attention(-1);
        shared
            .node
            .push(node("Identity", "extra", &["weights"], "other"));
        for mut graph in [attention(2), shared] {
            let before = graph.clone();
            tile(&mut graph);
            assert_eq!(graph, before);
        }
    }

    #[test]
    fn residuals_use_their_own_batch_and_share_original_weights() {
        let mut graph = GraphProto {
            node: vec![
                node(
                    "Conv",
                    "/encoder.0/dconv/layers.0/layers.0.0/Conv",
                    &["batch", "w", "b"],
                    "conv",
                ),
                node(
                    "Add",
                    "/encoder.0/dconv/Add_1",
                    &["batch", "conv"],
                    "result",
                ),
            ],
            ..Default::default()
        };
        let mut temporal = graph.clone();
        for n in &mut temporal.node {
            n.name = n.name.replace("/encoder", "/tencoder");
        }
        let before = temporal.clone();
        tile(&mut temporal);
        assert_eq!(before, temporal);
        tile(&mut graph);
        assert_eq!(graph.node[0].attribute[0].i, 0);
        let mut seen = HashSet::new();
        for n in &graph.node {
            for out in &n.output {
                assert!(seen.insert(out));
            }
        }
        for i in 0..PARTS {
            let input = &graph.node[0].output[i];
            let conv = &graph.node[1 + i * 2];
            let add = &graph.node[2 + i * 2];
            assert_eq!(conv.input, [input.as_str(), "w", "b"]);
            assert_eq!(add.input, [input.as_str(), conv.output[0].as_str()]);
            assert_eq!(add.output[0], graph.node.last().unwrap().input[i]);
        }
    }
}
