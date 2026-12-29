use flac_codec::stream::{
    ChannelAssignment, Frame, ResidualPartition, Residuals, Subframe, SubframeHeaderType,
    SubframeWidth,
};
use symphonia::core::errors::{Error, Result};

fn append<const MAX: u32, I: Into<i64>>(
    partitions: Vec<ResidualPartition<MAX, I>>,
    out: &mut Vec<i64>,
) {
    for partition in partitions {
        match partition {
            ResidualPartition::Standard { residuals, .. }
            | ResidualPartition::Escaped { residuals, .. } => {
                out.extend(residuals.into_iter().map(Into::into));
            }
            ResidualPartition::Constant { partition_len } => {
                out.resize(out.len() + partition_len, 0)
            }
        }
    }
}

fn reconstruct<I: Into<i64>>(
    out: &mut Vec<i64>,
    warm_up: Vec<I>,
    residuals: Residuals<I>,
    coefficients: &[i64],
    shift: u32,
    limit: i64,
) -> Result<()> {
    let order = coefficients.len();
    if order != warm_up.len() || order > 32 || shift > 15 {
        return Err(Error::DecodeError("invalid FLAC predictor"));
    }
    out.extend(warm_up.into_iter().map(Into::into));
    match residuals {
        Residuals::Method0 { partitions } => append(partitions, out),
        Residuals::Method1 { partitions } => append(partitions, out),
    }
    for i in order..out.len() {
        let prediction = out[i - order..i]
            .iter()
            .rev()
            .zip(coefficients)
            .map(|(value, coeff)| value * coeff)
            .sum::<i64>()
            >> shift;
        let sample = out[i] + prediction;
        if !(-limit..limit).contains(&sample) {
            return Err(Error::DecodeError("invalid FLAC sample"));
        }
        out[i] = sample;
    }
    Ok(())
}

fn unpack<I: Into<i64>>(frame: Subframe<I>, bits: u32, out: &mut Vec<i64>) -> Result<()> {
    out.clear();
    let limit = 1i64 << (bits - 1);
    let wasted = match frame {
        Subframe::Constant {
            sample,
            block_size,
            wasted_bps,
        } => {
            out.resize(usize::from(block_size), sample.into());
            wasted_bps
        }
        Subframe::Verbatim {
            samples,
            wasted_bps,
        } => {
            out.extend(samples.into_iter().map(Into::into));
            wasted_bps
        }
        Subframe::Fixed {
            order,
            warm_up,
            residuals,
            wasted_bps,
        } => {
            let coefficients = SubframeHeaderType::FIXED_COEFFS
                .get(usize::from(order))
                .ok_or(Error::DecodeError("invalid FLAC order"))?;
            reconstruct(out, warm_up, residuals, coefficients, 0, limit)?;
            wasted_bps
        }
        Subframe::Lpc {
            warm_up,
            coefficients,
            residuals,
            shift,
            wasted_bps,
            ..
        } => {
            let coefficients: Vec<_> = coefficients.into_iter().map(i64::from).collect();
            reconstruct(out, warm_up, residuals, &coefficients, shift, limit)?;
            wasted_bps
        }
    };
    if wasted != 0 {
        if wasted >= bits {
            return Err(Error::DecodeError("invalid FLAC wasted bits"));
        }
        let bound = limit >> wasted;
        for sample in out {
            if !(-bound..bound).contains(sample) {
                return Err(Error::DecodeError("invalid FLAC magnitude"));
            }
            *sample <<= wasted;
        }
    }
    Ok(())
}

pub(super) fn decode(
    frame: Frame,
    skip: usize,
    channels: &mut [Vec<i64>],
    pcm: &mut Vec<f32>,
) -> Result<()> {
    let size = usize::from(u16::from(frame.header.block_size));
    if channels.len() != frame.subframes.len() || skip >= size {
        return Err(Error::DecodeError("invalid FLAC block"));
    }
    for (subframe, channel) in frame.subframes.into_iter().zip(channels.iter_mut()) {
        match subframe {
            SubframeWidth::Common(data) => unpack(data, 32, channel)?,
            SubframeWidth::Wide(data) => unpack(data, 33, channel)?,
        }
        if channel.len() != size {
            return Err(Error::DecodeError("invalid FLAC partition"));
        }
    }
    pcm.clear();
    pcm.reserve((size - skip) * channels.len());
    for i in skip..size {
        match frame.header.channel_assignment {
            ChannelAssignment::Independent(_) => (),
            ChannelAssignment::LeftSide => channels[1][i] = channels[0][i] - channels[1][i],
            ChannelAssignment::SideRight => channels[0][i] += channels[1][i],
            ChannelAssignment::MidSide => {
                let side = channels[1][i];
                let right = channels[0][i] - (side >> 1);
                channels[0][i] = right + side;
                channels[1][i] = right;
            }
        }
        for channel in channels.iter() {
            let sample = i32::try_from(channel[i])
                .map_err(|_| Error::DecodeError("invalid FLAC channel"))?;
            pcm.push(sample as f32 * (1.0 / 2147483648.0));
        }
    }
    Ok(())
}
