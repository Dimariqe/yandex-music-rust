//! Иконки меню профиля. В оригинале это меню — iframe Яндекс ID (yandex.ru/user-id), и его
//! иконки приходят с сайта Яндекс ID, а не из app.asar. Поэтому при первом запуске код этой
//! страницы скачивается (около 1,5 МБ, один раз), иконки находятся в нём по началу контура
//! и сохраняются готовыми SVG в %APPDATA%\yamusic-rs\assets\id. Если сайт поменяется так,
//! что иконки не найдутся, меню просто покажется без них.

use crate::config::log;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

const PAGE: &str = "https://yandex.ru/user-id";

/// Имя файла и начало первого контура иконки в коде Яндекс ID.
const ICONS: [(&str, &str); 10] = [
    ("check", "M19.716 4.386"),
    ("close", "M19.207 6.207"),
    ("id", "M17.129 9.227"),
    ("settings", "M9.172 9.172"),
    ("support", "M5.719 2.535"),
    ("language", "M22 11.998"),
    ("appearance", "M15.106.409"),
    ("dark", "M3.57 17.898"),
    ("system", "M3 7a3 3 0 0 1 3-3h12"),
    ("logo", "M17.2116 8.40037"),
];

/// Готовые SVG по именам: значки (одноцветные, цвет задаёт `colorize` в Slint),
/// `logo` и `logo-dark` — логотип «Я ID» для светлой и тёмной темы.
pub type Svgs = HashMap<String, String>;

fn dir() -> PathBuf {
    crate::config::cache_dir().join("assets").join("id")
}

pub fn names() -> impl Iterator<Item = &'static str> {
    ICONS.iter().map(|(name, _)| *name).chain(["logo-dark"])
}

const MAX_ICON: usize = 128 << 10;
const MAX_RESOURCE: usize = 16 << 20;
const MAX_TOTAL: usize = 32 << 20;

fn limited_text(reader: impl Read, max: usize) -> std::io::Result<String> {
    let mut text = String::new();
    reader.take(max as u64 + 1).read_to_string(&mut text)?;
    if text.len() > max {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Ресурс слишком большой",
        ));
    }
    Ok(text)
}

fn cached_in(folder: &Path) -> Svgs {
    names()
        .filter_map(|name| {
            let path = folder.join(format!("{name}.svg"));
            let info = std::fs::symlink_metadata(&path).ok()?;
            if !info.is_file() || info.len() == 0 || info.len() > MAX_ICON as u64 {
                return None;
            }
            let text = limited_text(std::fs::File::open(path).ok()?, MAX_ICON).ok()?;
            Some((name.into(), text))
        })
        .collect()
}

pub fn cached() -> Svgs {
    cached_in(&dir())
}

/// Скачать код Яндекс ID и собрать иконки. Долго: звать из фонового потока.
pub fn download(missing: &[&str]) -> Result<Svgs, String> {
    let budget = Duration::from_secs(25);
    let deadline = std::time::Instant::now() + budget;
    let http = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;
    let mut remaining = MAX_TOTAL;
    gather(missing, |url| {
        let time = deadline.saturating_duration_since(std::time::Instant::now());
        if time.is_zero() || remaining == 0 || !url.starts_with("https://") {
            return Err("Ресурс недоступен".into());
        }
        let response = http
            .get(url)
            .timeout(time.min(Duration::from_secs(20)))
            .send()
            .map_err(|e| crate::config::chain(&e.without_url()))?;
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status()));
        }
        let limit = MAX_RESOURCE.min(remaining);
        if response
            .content_length()
            .is_some_and(|len| len > limit as u64)
        {
            return Err("Ресурс слишком большой".into());
        }
        remaining -= limit;
        let text = limited_text(response, limit).map_err(|e| e.to_string())?;
        remaining += limit - text.len();
        Ok(text)
    })
}

fn chunks(app: &str) -> impl Iterator<Item = &str> {
    let mut seen = HashSet::new();
    app.match_indices("chunks/chunk-")
        .filter_map(move |(at, _)| {
            let tail = &app[at + "chunks/".len()..];
            let length = tail
                .bytes()
                .take(256)
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
                .count();
            let name = &tail[..length];
            let name = &name[..name.find(".js")? + 3];
            seen.insert(name).then_some(name)
        })
}

fn gather(
    missing: &[&str],
    mut get: impl FnMut(&str) -> Result<String, String>,
) -> Result<Svgs, String> {
    let page = get(PAGE)?;
    let app_url = attr_ending(&page, "src=\"", "/app.js").ok_or("на странице нет app.js")?;
    let app = get(&app_url)?;
    let mut out = Svgs::new();
    let mut pending = ICONS
        .iter()
        .copied()
        .filter(|(name, _)| {
            missing.contains(name) || (*name == "logo" && missing.contains(&"logo-dark"))
        })
        .collect::<Vec<_>>();
    let mut logo = if pending.iter().any(|(name, _)| *name == "logo") {
        attr_ending(&page, "href=\"", ".css")
            .and_then(|url| get(&url).ok())
            .map(|css| logo_vars(&css))
    } else {
        None
    };
    if logo.is_none() {
        pending.retain(|(name, _)| *name != "logo");
    }
    let mut scan = |src: &str| {
        pending.retain(|&(name, mark)| {
            let Some(el) = svg_around(src, mark) else {
                return true;
            };
            if name == "logo" {
                if let Some(vars) = &mut logo {
                    for (file, scheme) in [("logo", "light"), ("logo-dark", "dark")] {
                        if missing.contains(&file) && !out.contains_key(file) {
                            vars.insert(
                                "--id-color-text-primary".into(),
                                format!("var(--id-default-color-{scheme}-text-primary)"),
                            );
                            if let Some(svg) = to_svg(el, vars) {
                                out.insert(file.into(), svg);
                            }
                        }
                    }
                }
                ["logo", "logo-dark"]
                    .iter()
                    .any(|key| missing.contains(key) && !out.contains_key(*key))
            } else if let Some(svg) = to_svg(el, &HashMap::new()) {
                out.insert(name.into(), svg);
                false
            } else {
                true
            }
        });
        pending.is_empty()
    };
    if !scan(&app) {
        if let Some(base) = between(&page, "__ASSETS_URL__ = \"", "\"") {
            for name in chunks(&app).take(256) {
                if let Ok(chunk) = get(&format!("{base}static/chunks/{name}")) {
                    if scan(&chunk) {
                        break;
                    }
                }
            }
        }
    }
    for (name, _) in pending {
        log(format!("Яндекс ID: иконка {name} не найдена"));
    }
    Ok(out)
}

fn save_in(folder: &Path, svgs: &Svgs) {
    if svgs.is_empty() || std::fs::create_dir_all(folder).is_err() {
        return;
    }
    for name in names() {
        let Some(svg) = svgs
            .get(name)
            .filter(|s| !s.is_empty() && s.len() <= MAX_ICON)
        else {
            continue;
        };
        let path = folder.join(format!("{name}.svg"));
        if std::fs::symlink_metadata(&path).is_ok_and(|info| !info.is_file()) {
            continue;
        }
        if let Ok(mut part) = tempfile::NamedTempFile::new_in(folder) {
            if part.write_all(svg.as_bytes()).is_ok() {
                let _ = part.persist(path);
            }
        }
    }
}

pub fn save(svgs: &Svgs) {
    save_in(&dir(), svgs);
}

fn between<'a>(s: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let a = s.find(start)? + start.len();
    Some(&s[a..a + s[a..].find(end)?])
}

/// Значение атрибута `prefix…`, которое заканчивается на `suffix` (адрес app.js, адрес css).
fn attr_ending(s: &str, prefix: &str, suffix: &str) -> Option<String> {
    s.match_indices(prefix).find_map(|(i, _)| {
        let v = &s[i + prefix.len()..];
        let v = &v[..v.find('"')?];
        (v.starts_with("https://") && v.ends_with(suffix)).then(|| v.to_string())
    })
}

/// Вызов `jsx("svg", …)` (React после сборки), внутри которого есть контур `mark`.
fn svg_around<'a>(src: &'a str, mark: &str) -> Option<&'a str> {
    let at = src.find(&format!("d:\"{mark}"))?;
    let start = src[..at].rfind("(\"svg\",")?;
    let mut depth = 0usize;
    let mut string = None;
    let mut escaped = false;
    for (i, b) in src[start..].bytes().take(MAX_ICON).enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(quote) = string {
            if b == b'\\' {
                escaped = true;
            } else if b == quote {
                string = None;
            }
        } else if matches!(b, b'\'' | b'"' | b'`') {
            string = Some(b);
        } else if b == b'(' {
            depth += 1;
        } else if b == b')' {
            depth -= 1;
            if depth == 0 {
                return (start + i > at).then_some(&src[start..start + i + 1]);
            }
        }
    }
    None
}

/// Собрать SVG из вызовов `jsx("path", {…})`. Ветку `else` у `язык === "ru" ? … : …` пропускаем:
/// она перед вызовом стоит после `):`, а у дочернего элемента перед ним `children:`.
fn to_svg(el: &str, vars: &HashMap<String, String>) -> Option<String> {
    let view_box = between(el, "viewBox:\"", "\"")?;
    let root_fill = if el[..el.find("children")?].contains("fill:\"none\"") { " fill=\"none\"" } else { "" };
    let mut body = String::new();
    let mut rest = el;
    while let Some(i) = rest.find(".jsx(\"") {
        let before = rest[..i].trim_end_matches(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$');
        let call = &rest[i + ".jsx(\"".len()..];
        rest = call;
        let Some(tag_end) = call.find('"') else { break };
        let tag = &call[..tag_end];
        if !matches!(tag, "path" | "circle" | "rect") {
            continue;
        }
        if before.ends_with("):") {
            continue;
        }
        let props = between(call, "{", "}")?;
        body.push('<');
        body.push_str(tag);
        for (key, value) in props_of(props) {
            let value = resolve(&value, vars);
            let value = if value == "currentColor" { "#000".to_string() } else { value };
            body.push_str(&format!(" {}=\"{}\"", kebab(key), value.replace('"', "")));
        }
        body.push_str("/>");
    }
    if body.is_empty() || body.len() > MAX_ICON {
        return None;
    }
    let svg = format!("<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"{view_box}\"{root_fill}>{body}</svg>");
    // Проверка, что Slint такое прочитает.
    slint::Image::load_from_svg_data(svg.as_bytes()).ok()?;
    Some(svg)
}

/// Пары `ключ:"значение"` из объекта свойств.
fn props_of(props: &str) -> Vec<(&str, String)> {
    let mut out = Vec::new();
    let mut rest = props;
    while let Some(colon) = rest.find(":\"") {
        let key = rest[..colon].rsplit([',', '{']).next().unwrap_or("").trim();
        let value_start = colon + 2;
        let Some(len) = rest[value_start..].find('"') else { break };
        if key.chars().all(|c| c.is_ascii_alphabetic()) && !key.is_empty() {
            out.push((key, rest[value_start..value_start + len].to_string()));
        }
        rest = &rest[value_start + len + 1..];
    }
    out
}

fn kebab(key: &str) -> String {
    let mut out = String::new();
    for c in key.chars() {
        if c.is_ascii_uppercase() {
            out.push('-');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Все объявления `--имя: значение` из CSS (первое встреченное).
fn css_vars(css: &str) -> HashMap<String, String> {
    let mut vars = HashMap::new();
    for decl in css.split([';', '{', '}']) {
        let Some((name, value)) = decl.split_once(':') else {
            continue;
        };
        let name = name.trim();
        if name.starts_with("--")
            && name.len() > 2
            && name[2..]
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        {
            vars.entry(name.to_string())
                .or_insert_with(|| value.trim().to_string());
        }
    }
    vars
}

/// Цвета логотипа: правило с `--id-logo-short-width` (знак «Я ID» без надписи «Яндекс»)
/// и основной цвет текста нужной темы.
fn logo_vars(css: &str) -> HashMap<String, String> {
    let mut vars = css_vars(css);
    if let Some(at) = css.find("var(--id-logo-short-width)") {
        let start = css[..at].rfind('{').map_or(0, |s| s + 1);
        let end = at + css[at..].find('}').unwrap_or(0);
        vars.extend(css_vars(&css[start..end]));
    }
    vars
}

/// Раскрыть `var(--имя)` по таблице, с защитой от зацикливания.
fn resolve(value: &str, vars: &HashMap<String, String>) -> String {
    let mut v = value.trim().to_string();
    for _ in 0..8 {
        let Some(name) = v.strip_prefix("var(").and_then(|s| s.strip_suffix(')')) else { break };
        let name = name.split(',').next().unwrap_or("").trim();
        match vars.get(name) {
            Some(next) => v = next.trim().to_string(),
            None => break,
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_missing_icons_are_fetched_and_chunk_discovery_stops_when_complete() {
        let mut urls = Vec::new();
        let data=gather(&["check"],|url|{
            urls.push(url.to_string());
            match url {
                PAGE=>Ok(r#"__ASSETS_URL__ = "https://assets.test/" <script src="https://assets.test/app.js"></script><link href="https://assets.test/app.css">"#.to_string()),
                "https://assets.test/app.js"=>Ok("chunks/chunk-a.js chunks/chunk-a.js chunks/chunk-../unsafe.js chunks/chunk-b.js chunks/chunk-c.js".into()),
                "https://assets.test/static/chunks/chunk-a.js"=>Err("gone".into()),
                "https://assets.test/static/chunks/chunk-b.js"=>Ok(r#"a.jsx("svg",{viewBox:"0 0 24 24",children:a.jsx("path",{stroke:"rgb(1,2,3)",d:"M19.716 4.386L14 18Z"})});b.jsx("path",{d:"M0 0L1 1Z"})"#.to_string()),
                _=>panic!("unexpected request {url}"),
            }
        }).unwrap();
        assert_eq!(urls.len(), 4);
        assert_eq!(data.len(), 1);
        assert!(data["check"].contains("M19.716"));
        assert!(!data["check"].contains("M0 0"));
    }

    #[test]
    fn logo_variants_keep_their_own_theme_and_missing_styles_do_not_hide_other_icons() {
        for styles in [true, false] {
            let icons=gather(&["check","logo","logo-dark"],|url|match url{
                PAGE=>Ok(r#"<script src="https://assets.test/app.js"></script><link href="https://assets.test/app.css">"#.into()),
                "https://assets.test/app.js"=>Ok(r#"("svg",{viewBox:"0 0 24 24",children:a.jsx("path",{d:"M19.716 4.386L14 18Z"})})("svg",{viewBox:"0 0 24 24",children:a.jsx("path",{d:"M17.2116 8.40037L14 18Z",fill:"var(--id-color-text-primary)"})})"#.into()),
                "https://assets.test/app.css" if styles=>Ok(":root{--id-default-color-light-text-primary:#101010;--id-default-color-dark-text-primary:#fafafa}".into()),
                "https://assets.test/app.css"=>Err("timeout".into()),
                _=>panic!("unexpected request {url}"),
            }).unwrap();
            assert!(icons.contains_key("check"));
            if styles {
                assert!(icons["logo"].contains("#101010"));
                assert!(icons["logo-dark"].contains("#fafafa"));
            } else {
                assert_eq!(icons.len(), 1);
            }
        }
    }

    #[test]
    fn cache_limits_each_file_and_keeps_other_icons_during_repair() {
        let folder = tempfile::tempdir().unwrap();
        let dir = folder.path();
        let icon = |color| {
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 8 8"><circle cx="4" cy="4" r="3" fill="{color}"/></svg>"#
            )
        };
        let one = icon("blue");
        let two = icon("red");
        let initial = Svgs::from([
            ("check".into(), one.clone()),
            ("system".into(), two.clone()),
        ]);
        save_in(dir, &initial);
        assert_eq!(cached_in(dir), initial);
        std::fs::File::create(dir.join("check.svg"))
            .unwrap()
            .set_len(MAX_ICON as u64 + 1)
            .unwrap();
        std::fs::write(dir.join("logo.svg"), [0xff]).unwrap();
        assert_eq!(cached_in(dir), Svgs::from([("system".into(), two.clone())]));
        save_in(
            dir,
            &Svgs::from([("unexpected".into(), one.clone()), ("check".into(), one)]),
        );
        assert_eq!(cached_in(dir), initial);
        assert_eq!(dir.read_dir().unwrap().count(), 3);
        assert_eq!(limited_text(&b"test"[..], 4).unwrap(), "test");
        assert!(limited_text(&b"tests"[..], 4).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn cached_profile_icons_do_not_follow_links() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("file");
        let icon = folder.path().join("check.svg");
        std::fs::write(&file, b"unchanged").unwrap();
        std::os::unix::fs::symlink(&file, &icon).unwrap();
        assert!(cached_in(folder.path()).is_empty());
        save_in(
            folder.path(),
            &Svgs::from([("check".into(), "data".into())]),
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"unchanged");
        assert!(icon.is_symlink());
    }

    #[test]
    fn jsx_to_svg() {
        let el = r#"("svg",e(s({width:24,fill:"none",viewBox:"0 0 24 24"},r),{children:a.jsx("path",{fill:"currentColor",fillRule:"evenodd",d:"M1 1h2v2z"})}))"#;
        assert_eq!(
            to_svg(el, &HashMap::new()).unwrap(),
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none"><path fill="#000" fill-rule="evenodd" d="M1 1h2v2z"/></svg>"##
        );
    }

    #[test]
    fn ternary_else_skipped() {
        let el = r#"("svg",{viewBox:"0 0 62 30",children:[s.jsx("circle",{cx:"15",r:"15",fill:"var(--bg)"}),"ru"===o?s.jsx("path",{d:"M1 1z",fill:"red"}):s.jsx("path",{d:"M2 2z",fill:"red"})]})"#;
        let vars = HashMap::from([("--bg".to_string(), "#fc3f1d".to_string())]);
        let svg = to_svg(el, &vars).unwrap();
        assert!(svg.contains(r##"<circle cx="15" r="15" fill="#fc3f1d"/>"##));
        assert!(svg.contains("M1 1z") && !svg.contains("M2 2z"));
    }

    /// Нужна сеть: проверяет, что на живом сайте находятся все иконки.
    #[test]
    #[ignore]
    fn live() {
        let svgs = download(&names().collect::<Vec<_>>()).unwrap();
        assert_eq!(svgs.len(), 11, "{:?}", svgs.keys());
    }
}
