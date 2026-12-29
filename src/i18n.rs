//! Перевод интерфейса словарями официального приложения (ru, en, uz, kk) из app.asar.
//! Словарь — «русская строка → строка на выбранном языке»: русские строки интерфейса
//! совпадают с русским словарём оригинала, так что ключи не нужны.

use crate::assets::Asar;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};

const CHUNKS: &str = "app/_next/static/chunks";

thread_local! {
    static DICT: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
}

/// Строка на текущем языке; если перевода нет — как есть.
pub fn tr(s: &str) -> String {
    DICT.with(|d| d.borrow().get(s).cloned()).unwrap_or_else(|| s.to_string())
}

/// Загружает словарь для `lang`. Для ru словарь пустой.
pub fn set_lang(lang: &str) {
    let dict = if lang == "ru" { HashMap::new() } else { load(lang).unwrap_or_default() };
    DICT.with(|d| *d.borrow_mut() = dict);
}

/// Есть ли откуда взять словари: без официального клиента остаётся только русский.
pub fn available() -> bool {
    Asar::open().is_some()
}

fn load(lang: &str) -> Option<HashMap<String, String>> {
    let mut asar = Asar::open()?;
    let mut ru = None;
    let mut target = None;
    for name in asar.list(CHUNKS) {
        if !name.ends_with(".js") {
            continue;
        }
        let path = format!("{CHUNKS}/{name}");
        let Some(head) = asar.read_prefix(&path, 200) else {
            continue;
        };
        if !String::from_utf8_lossy(&head).contains("JSON.parse('{\"a11y") {
            continue;
        }
        let Some(dict) = asar.read(&path).and_then(|b| parse(&String::from_utf8_lossy(&b))) else { continue };
        match detect(&dict) {
            Some("ru") => ru = Some(dict),
            Some(l) if l == lang => target = Some(dict),
            _ => {}
        }
        if ru.is_some() && target.is_some() {
            break;
        }
    }
    Some(translations(ru?, target?))
}

fn translations(
    ru: BTreeMap<String, String>,
    mut target: BTreeMap<String, String>,
) -> HashMap<String, String> {
    let mut out = HashMap::with_capacity(ru.len().min(target.len()));
    for (key, text) in ru {
        if let Some(t) = target.remove(&key) {
            out.entry(text).or_insert(t);
        }
    }
    out
}

fn detect(d: &BTreeMap<String, String>) -> Option<&'static str> {
    let labels = [
        "a11y-regions.player",
        "entity-names.track",
        "entity-names.top-artists",
        "entity-names.text",
    ];
    let mut latin = 0;
    let mut cyrillic = 0;
    let mut kazakh = false;
    for c in labels
        .iter()
        .filter_map(|k| d.get(*k))
        .flat_map(|s| s.chars())
    {
        latin += usize::from(c.is_ascii_alphabetic());
        cyrillic += usize::from(('\u{400}'..='\u{4ff}').contains(&c));
        kazakh |= "қңүұәөғһіҚҢҮҰӘӨҒҺІ".contains(c);
    }
    if latin > cyrillic {
        let uz = d.values().any(|text| {
            let mut last = ' ';
            for c in text.chars() {
                if matches!(last, 'o' | 'O' | 'g' | 'G') && matches!(c, 'ʻ' | '‘' | 'ʼ') {
                    return true;
                }
                last = c;
            }
            false
        });
        Some(if uz { "uz" } else { "en" })
    } else if cyrillic > 0 {
        Some(if kazakh { "kk" } else { "ru" })
    } else {
        None
    }
}

#[derive(serde::Deserialize)]
struct MessagePart {
    #[serde(rename = "type")]
    kind: Option<u64>,
    value: Option<String>,
}

fn parse(js: &str) -> Option<BTreeMap<String, String>> {
    let (_, value) = js.split_once("JSON.parse('")?;
    let decoded = unescape_js(value)?;
    let data: BTreeMap<String, Vec<MessagePart>> = match serde_json::from_str(&decoded) {
        Ok(messages) => messages,
        Err(_) => {
            let entries: BTreeMap<String, serde_json::Value> =
                serde_json::from_str(&decoded).ok()?;
            entries
                .into_iter()
                .filter_map(|(key, value)| Some((key, serde_json::from_value(value).ok()?)))
                .collect()
        }
    };
    Some(
        data.into_iter()
            .filter_map(|(key, parts)| {
                let mut s = String::new();
                for p in parts {
                    let text = p.value?;
                    match p.kind? {
                        0 if s.is_empty() => s = text,
                        0 => s.push_str(&text),
                        1 => {
                            s.push('{');
                            s.push_str(&text);
                            s.push('}');
                        }
                        _ => return None,
                    }
                }
                if s.contains('\u{a0}') {
                    s = s.replace('\u{a0}', " ");
                }
                Some((key, s))
            })
            .collect(),
    )
}

fn unescape_js(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\'' {
            return it.as_str().trim_start().starts_with(')').then_some(out);
        }
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next()? {
            code @ ('x' | 'u') => {
                let read = |it: &mut std::str::Chars<'_>, n: usize| {
                    (0..n).try_fold(0u32, |v, _| Some(16 * v + it.next()?.to_digit(16)?))
                };
                let mut cp = read(&mut it, if code == 'x' { 2 } else { 4 })?;
                if (0xd800..=0xdbff).contains(&cp) {
                    if it.next()? != '\\' || it.next()? != 'u' {
                        return None;
                    }
                    let low = read(&mut it, 4)?;
                    if !(0xdc00..=0xdfff).contains(&low) {
                        return None;
                    }
                    cp = 0x10000 + ((cp - 0xd800) << 10) + low - 0xdc00;
                }
                out.push(char::from_u32(cp)?);
            }
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            other => out.push(other),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictionaries_use_the_language_of_the_labels_and_resolve_duplicate_strings_consistently() {
        let mut labels = BTreeMap::from([
            ("entity-names.text".into(), "Matn".into()),
            ("entity-names.track".into(), "Trek".into()),
            ("example".into(), "Қазақша".into()),
            ("last".into(), "ko‘rish".into()),
        ]);
        assert_eq!(detect(&labels), Some("uz"));
        labels.remove("last");
        assert_eq!(detect(&labels), Some("en"));
        labels.insert("entity-names.text".into(), "Мәтін".into());
        labels.insert("entity-names.track".into(), "Трек".into());
        assert_eq!(detect(&labels), Some("kk"));
        labels.insert("entity-names.text".into(), "Текст".into());
        assert_eq!(detect(&labels), Some("ru"));
        let ru = BTreeMap::from([
            ("promo".into(), "Войти".into()),
            ("authorization".into(), "Войти".into()),
        ]);
        let kk = BTreeMap::from([
            ("authorization".into(), "Кіру".into()),
            ("promo".into(), "Қосу".into()),
        ]);
        assert_eq!(translations(ru, kk)["Войти"], "Кіру");
    }

    #[test]
    fn dictionary_messages_preserve_escaped_text_and_skip_only_invalid_labels() {
        let js = r#"JSON.parse('{"ok":[{"type":0,"value":"O\u02bbz\x20\ud83d\ude00\u00a0"},{"type":1,"value":"name"}],"skip":[{"type":6,"value":"plural"}],"bad":123,"apostrophe":[{"type":0,"value":"Don\'t"}]}');f('other')"#;
        let dict = parse(js).unwrap();
        assert_eq!(dict.len(), 2);
        assert_eq!(dict["ok"], "Oʻz 😀 {name}");
        assert_eq!(dict["apostrophe"], "Don't");
        for bad in [
            r#"JSON.parse('{"bad":"\ud800"}')"#,
            "JSON.parse('{}",
            "JSON.parse('{')",
        ] {
            assert!(parse(bad).is_none());
        }
    }
}
