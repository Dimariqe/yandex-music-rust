//! Шрифты и иконки берутся из установленного официального приложения (app.asar).
//! В репозитории их нет. Если приложение не установлено, те же файлы один раз скачиваются
//! с веб-версии music.yandex.ru в кэш (`config::cache_dir`) и дальше читаются оттуда.

use crate::config::log;

mod controls;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

const MAX_ASSET: usize = 16 << 20;

#[derive(serde::Deserialize)]
struct ArchiveEntry {
    files: Option<std::collections::BTreeMap<String, ArchiveEntry>>,
    offset: Option<String>,
    size: Option<u64>,
}

pub struct Asar {
    file: File,
    base: u64,
    length: u64,
    index: ArchiveEntry,
}

/// Официального клиента под Linux нет, там ассеты только с сайта.
fn asar_path() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let app = "Яндекс Музыка.app/Contents/Resources/app.asar";
        [
            std::env::home_dir().map(|home| home.join("Applications")),
            Some(PathBuf::from("/Applications")),
        ]
        .into_iter()
        .flatten()
        .map(|dir| dir.join(app))
        .find(|path| path.is_file())
    }
    #[cfg(not(target_os = "macos"))]
    {
        if cfg!(not(windows)) {
            return None;
        }
        let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
        Some(PathBuf::from(local).join("Programs").join("YandexMusic").join("resources").join("app.asar"))
    }
}

impl Asar {
    pub fn open() -> Option<Asar> {
        Self::from_file(File::open(asar_path()?).ok()?)
    }

    fn from_file(mut file: File) -> Option<Asar> {
        let length = file.metadata().ok()?.len();
        let mut head = [0u8; 16];
        file.read_exact(&mut head).ok()?;
        let u = |i: usize| u32::from_le_bytes(head[i..i + 4].try_into().unwrap());
        let header_size = u64::from(u(4));
        let base = 8 + header_size;
        let json_len = u(12) as usize;
        if u(0) != 4 || u64::from(u(8)) + 4 != header_size || base > length
            || json_len > MAX_ASSET || json_len.next_multiple_of(4) as u64 + 8 != header_size {
            return None;
        }
        let mut json = vec![0u8; json_len];
        file.read_exact(&mut json).ok()?;
        let index: ArchiveEntry = serde_json::from_slice(&json).ok()?;
        index.files.as_ref()?;
        Some(Asar { file, base, length, index })
    }

    fn entry(&self, path: &str) -> Option<&ArchiveEntry> {
        let mut node = &self.index;
        for part in path.split('/') {
            node = node.files.as_ref()?.get(part)?;
        }
        Some(node)
    }

    pub fn list(&self, dir: &str) -> Vec<String> {
        self.entry(dir)
            .and_then(|n| n.files.as_ref())
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Первые `n` байт файла — чтобы не читать целиком всё подряд.
    pub fn read_prefix(&mut self, path: &str, n: usize) -> Option<Vec<u8>> {
        let entry = self.entry(path)?;
        let offset: u64 = entry.offset.as_ref()?.parse().ok()?;
        let start = self.base.checked_add(offset)?;
        let size = entry.size?;
        if size > self.length.checked_sub(start)? {
            return None;
        }
        let size = usize::try_from(size.min(n as u64)).ok()?;
        if size > MAX_ASSET {
            return None;
        }
        self.file.seek(SeekFrom::Start(start)).ok()?;
        let mut buf = vec![0u8; size];
        self.file.read_exact(&mut buf).ok()?;
        Some(buf)
    }

    pub fn read(&mut self, path: &str) -> Option<Vec<u8>> {
        self.read_prefix(path, usize::MAX)
    }
}

/// Откуда читать шрифты и спрайт: архив оригинала или кэш файлов веб-версии.
pub enum Source {
    Asar(Asar),
    Web(WebCache),
}

impl Source {
    pub fn open() -> Source {
        match Asar::open() {
            Some(a) => Source::Asar(a),
            None => Source::Web(WebCache::new()),
        }
    }

    /// `path` — как в архиве: `app/fonts/…`, `app/icons/…`.
    fn read<T>(&mut self, path: &str, decode: fn(&[u8]) -> Option<T>) -> Option<T> {
        match self {
            Source::Asar(a) => decode(&a.read(path)?),
            Source::Web(w) => w.read(path, decode),
        }
    }
}

/// Файлы веб-версии: music.yandex.ru отдаёт те же `/fonts/*.woff` и `/icons/sprite.svg`.
pub struct WebCache {
    dir: PathBuf,
    http: Option<reqwest::blocking::Client>,
}

const WEB_ORIGIN: &str = "https://music.yandex.ru";

impl WebCache {
    fn new() -> WebCache {
        WebCache { dir: crate::config::cache_dir().join("assets"), http: None }
    }

    fn read<T>(&mut self, path: &str, decode: fn(&[u8]) -> Option<T>) -> Option<T> {
        self.read_from(WEB_ORIGIN, path, decode)
    }

    fn read_from<T>(&mut self, origin: &str, path: &str, decode: fn(&[u8]) -> Option<T>) -> Option<T> {
        let rel = path.strip_prefix("app/")?;
        if !(rel.starts_with("fonts/") || rel.starts_with("icons/")) || rel.contains("..")
            || rel.contains(['\\', ':']) {
            return None;
        }
        let file = self.dir.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        if let Some(value) = File::open(&file).ok().and_then(|f| {
            let metadata = f.metadata().ok()?;
            if !metadata.is_file() || metadata.len() > MAX_ASSET as u64 {
                return None;
            }
            decode(&bounded_read(f)?)
        }) {
            return Some(value);
        }
        if self.http.is_none() {
            self.http = reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(15))
                .connect_timeout(std::time::Duration::from_secs(5))
                .build().ok();
        }
        let resp = self.http.as_ref()?.get(format!("{origin}/{rel}")).send().ok()?;
        if !resp.status().is_success() {
            log(format!("ассет {rel}: HTTP {}", resp.status()));
            return None;
        }
        if resp.content_length().is_some_and(|len| len > MAX_ASSET as u64) {
            return None;
        }
        let bytes = bounded_read(resp)?;
        let Some(value) = decode(&bytes) else {
            log(format!("ассет {rel}: неожиданный ответ"));
            return None;
        };
        if let Some(parent) = file.parent() {
            if std::fs::create_dir_all(parent).is_ok() {
                if let Ok(mut part) = tempfile::NamedTempFile::new_in(parent) {
                    if part.write_all(&bytes).is_ok() {
                        let _ = part.persist(&file);
                    }
                }
            }
        }
        Some(value)
    }
}

fn bounded_read(reader: impl Read) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(MAX_ASSET as u64 + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= MAX_ASSET).then_some(bytes)
}

/// WOFF 1.0 → обычный sfnt (TTF/OTF), который понимает fontique.
pub fn woff_to_sfnt(w: &[u8]) -> Option<Vec<u8>> {
    let be32 = |i: usize| -> Option<u32> { Some(u32::from_be_bytes(w.get(i..i + 4)?.try_into().ok()?)) };
    let be16 = |i: usize| -> Option<u16> { Some(u16::from_be_bytes(w.get(i..i + 2)?.try_into().ok()?)) };
    if w.len() > MAX_ASSET || w.get(..4)? != b"wOFF" || be32(8)? as usize != w.len() || be16(14)? != 0 {
        return None;
    }
    let n = usize::from(be16(12)?);
    let total = be32(16)? as usize;
    let directory = 44 + n * 20;
    if !(1..=4095).contains(&n) || directory > w.len() || !(12 + n * 16..=MAX_ASSET).contains(&total) {
        return None;
    }
    let mut ranges = Vec::with_capacity(n);
    let mut expected = 12 + n * 16;
    for i in 0..n {
        let e = 44 + i * 20;
        let (off, comp, orig) = (be32(e + 4)? as usize, be32(e + 8)? as usize, be32(e + 12)? as usize);
        if off < directory || !off.is_multiple_of(4) || comp > orig || orig > total || comp > w.len().checked_sub(off)? {
            return None;
        }
        if i != 0 && be32(e - 20)? >= be32(e)? {
            return None;
        }
        expected += orig.next_multiple_of(4);
        if expected > total {
            return None;
        }
        ranges.push((off, off + comp));
    }
    ranges.sort_unstable();
    if expected != total || ranges.windows(2).any(|p| p[0].1 > p[1].0) {
        return None;
    }
    let log2 = n.ilog2();
    let span = 16usize << log2;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&w[4..8]);
    out.extend_from_slice(&(n as u16).to_be_bytes());
    out.extend_from_slice(&(span as u16).to_be_bytes());
    out.extend_from_slice(&(log2 as u16).to_be_bytes());
    out.extend_from_slice(&((n * 16 - span) as u16).to_be_bytes());
    out.resize(12 + n * 16, 0);
    for i in 0..n {
        let e = 44 + i * 20;
        let dst = 12 + i * 16;
        let (off, comp, orig) = (be32(e + 4)? as usize, be32(e + 8)? as usize, be32(e + 12)? as usize);
        let offset = out.len() as u32;
        out[dst..dst + 4].copy_from_slice(&w[e..e + 4]);
        out[dst + 4..dst + 8].copy_from_slice(&w[e + 16..e + 20]);
        out[dst + 8..dst + 12].copy_from_slice(&offset.to_be_bytes());
        out[dst + 12..dst + 16].copy_from_slice(&w[e + 12..e + 16]);
        let raw = &w[off..off + comp];
        if comp < orig {
            let data = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(raw, orig).ok()?;
            if data.len() != orig {
                return None;
            }
            out.extend_from_slice(&data);
        } else {
            out.extend_from_slice(raw);
        }
        out.resize(out.len().next_multiple_of(4), 0);
    }
    Some(out)
}

const FONTS: &[&str] = &[
    "YSText-Regular",
    "YSText-Medium",
    "YSText-Bold",
    "YSText-Heavy",
    "YSText-Black",
    "YSText-Light",
    "YSMusic-HeadlineBold",
];

pub fn read_fonts(asar:&mut Source)->Vec<Vec<u8>> {
    FONTS.iter().filter_map(|name|asar.read(&format!("app/fonts/{name}.woff"),woff_to_sfnt)).collect()
}

#[cfg(windows)]
pub fn ensure_windows_fallback() {
    use slint::fontique_011::fontique::GenericFamily;
    let mut fonts = slint::fontique_011::shared_collection();
    if [GenericFamily::SansSerif, GenericFamily::SystemUi]
        .into_iter()
        .any(|family| fonts.generic_families(family).next().is_some())
    {
        return;
    }
    let fallback = ["Tahoma", "Liberation Sans", "DejaVu Sans", "Noto Sans"]
        .into_iter()
        .find_map(|name| fonts.family_id(name));
    if let Some(id) = fallback {
        fonts.set_generic_families(GenericFamily::SansSerif, std::iter::once(id));
    }
}

pub fn register_fonts(fonts:Vec<Vec<u8>>) {
    use slint::fontique_011::fontique;
    let mut collection=slint::fontique_011::shared_collection();
    for sfnt in fonts {
        collection.register_fonts(fontique::Blob::new(std::sync::Arc::new(sfnt)),None);
    }
}

/// Символы спрайта как отдельные SVG. `currentColor` становится белым, цвет задаёт `colorize` в Slint.
#[derive(Default)]
pub struct Sprite {
    src: String,
    ids: HashMap<Box<str>, usize>,
}

impl Sprite {
    pub fn load(asar: &mut Source) -> Option<Sprite> {
        asar.read("app/icons/sprite.svg", Self::parse)
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        if !bytes.windows(4).take(512).any(|s| s == b"<svg") {
            return None;
        }
        let src = std::str::from_utf8(bytes).ok()?;
        if !src.contains("<symbol") || !src.contains("</svg>") {
            return None;
        }
        let mut ids = HashMap::new();
        for (at, _) in src.match_indices("id=\"") {
            if at == 0 || !bytes[at-1].is_ascii_whitespace() {
                continue;
            }
            let start = at + 4;
            let name = &src[start..];
            let end = name.as_bytes().iter().take(256).position(|&b| b == b'"')?;
            if ids.len() >= 8192 {
                return None;
            }
            ids.entry(Box::from(&name[..end])).or_insert(at);
        }
        if ids.is_empty() { return None; }
        Some(Self { src: src.to_owned(), ids })
    }

    fn element_by_id(&self, id: &str) -> Option<&str> {
        let at = *self.ids.get(id)?;
        let start = self.src[..at].rfind('<')?;
        let tag: String = self.src[start + 1..].chars().take_while(|c| c.is_alphanumeric()).collect();
        let close = format!("</{tag}>");
        let head_end = start + self.src[start..].find('>')?;
        if self.src[..=head_end].ends_with("/>") {
            return Some(&self.src[start..=head_end]);
        }
        let end = head_end + self.src[head_end..].find(&close)? + close.len();
        Some(&self.src[start..end])
    }

    pub fn svg(&self, id: &str, vars: &HashMap<&str, &str>) -> Option<String> {
        let sym = self.element_by_id(id)?;
        if !sym.starts_with("<symbol") { return None; }
        let head_end = sym.find('>')?;
        let head = &sym[..head_end];
        let view_box = head.split("viewBox=\"").nth(1)?.split('"').next()?;
        let body = sym.get(head_end + 1..)?.strip_suffix("</symbol>")?;
        if body.trim().is_empty() { return None; }
        let mut defs = String::new();
        let mut seen = std::collections::HashSet::new();
        for part in body.split("url(#").skip(1) {
            let (rid, _) = part.split_once(')')?;
            if rid.len() > 255 || !seen.insert(rid) { continue; }
            if seen.len() > 256 { return None; }
            if !body.contains(&format!("id=\"{rid}\"")) {
                if let Some(el) = self.element_by_id(rid) {
                    if el.len() + defs.len() > 1 << 20 { return None; }
                    defs.push_str(el);
                }
            }
        }
        let mut body = body.replace("currentColor", vars.get("currentColor").copied().unwrap_or("#fff"));
        let mut cursor = 0;
        while let Some(at) = body[cursor..].find("var(--").map(|i| cursor + i) {
            let end = at + body[at..].find(')')?;
            let inner = &body[at + 4..end];
            let (name, fallback) = inner.split_once(',').unwrap_or((inner, "#000"));
            let value = vars.get(name.trim()).copied().unwrap_or(fallback.trim()).to_string();
            if value.contains("var(--") { return None; }
            cursor = at + value.len();
            body.replace_range(at..=end, &value);
        }
        // Заливка корня — как у символа: без атрибута путь заливается чёрным, как в браузере.
        let fill = if head.contains("fill=\"none\"") { " fill=\"none\"" } else { "" };
        Some(format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"{view_box}\"{fill}><defs>{defs}</defs>{body}</svg>"
        ))
    }

    pub fn image(&self, id: &str, vars: &HashMap<&str, &str>) -> slint::Image {
        self.svg(id, vars)
            .and_then(|s| slint::Image::load_from_svg_data(s.as_bytes()).ok())
            .or_else(|| controls::image(id))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_boundaries_are_checked_before_reading_data() {
        use std::io::Write;
        fn archive(size: u64, offset: u64) -> File {
            let mut file = tempfile::tempfile().unwrap();
            let index = serde_json::json!({"files":{
                "entry":{"size":size,"offset":offset.to_string()},
                "root":{"files":{
                    "z.js":{"offset":"2","size":2,"integrity":{"algorithm":"test","blocks":["a","b"]}},
                    "a.js":{"offset":"0","size":2},
                    "outside":{"size":256,"unpacked":true}
                }}
            }}).to_string();
            let n = index.len() as u32;
            let block = n.next_multiple_of(4) + 8;
            for x in [4, block, block - 4, n] {
                file.write_all(&x.to_le_bytes()).unwrap();
            }
            file.write_all(index.as_bytes()).unwrap();
            file.seek(SeekFrom::Start(u64::from(block + 8))).unwrap();
            file.write_all(b"data").unwrap();
            file.rewind().unwrap();
            file
        }
        let mut valid = Asar::from_file(archive(4, 0)).unwrap();
        assert_eq!(valid.read_prefix("entry", 2).unwrap(), b"da");
        assert_eq!(valid.read("entry").unwrap(), b"data");
        assert_eq!(valid.list("root"), ["a.js", "outside", "z.js"]);
        assert_eq!(valid.read("root/z.js").unwrap(), b"ta");
        assert_eq!(valid.read("root/a.js").unwrap(), b"da");
        assert!(valid.read("root/outside").is_none());
        assert!(valid.read("root").is_none());
        assert!(valid.read("root/../entry").is_none());
        assert!(valid.list("entry").is_empty());
        for (size, offset) in [(5, 0), (3, 2), (u64::MAX, 0), (1, u64::MAX)] {
            let mut bad = Asar::from_file(archive(size, offset)).unwrap();
            assert!(bad.read("entry").is_none());
        }
        let mut broken = archive(4, 0);
        broken.seek(SeekFrom::Start(12)).unwrap();
        broken.write_all(&u32::MAX.to_le_bytes()).unwrap();
        broken.rewind().unwrap();
        assert!(Asar::from_file(broken).is_none());
    }

    fn woff(data: &[u8], original: usize) -> Vec<u8> {
        let mut bytes = vec![0; 64];
        bytes[..4].copy_from_slice(b"wOFF");
        bytes[4..8].copy_from_slice(&0x10000u32.to_be_bytes());
        bytes[12..14].copy_from_slice(&1u16.to_be_bytes());
        let total = 28 + original.next_multiple_of(4);
        bytes[16..20].copy_from_slice(&(total as u32).to_be_bytes());
        bytes[44..48].copy_from_slice(b"test");
        bytes[48..52].copy_from_slice(&64u32.to_be_bytes());
        bytes[52..56].copy_from_slice(&(data.len() as u32).to_be_bytes());
        bytes[56..60].copy_from_slice(&(original as u32).to_be_bytes());
        bytes.extend_from_slice(data);
        bytes.resize(bytes.len().next_multiple_of(4), 0);
        let len = bytes.len() as u32;
        bytes[8..12].copy_from_slice(&len.to_be_bytes());
        bytes
    }

    #[test]
    fn font_rejects_empty_directories_and_inconsistent_table_sizes() {
        let mut empty = woff(&[], 0);
        empty[12..14].fill(0);
        assert!(woff_to_sfnt(&empty).is_none());
        let body = [0x6a; 4097];
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(&body, 6);
        for n in [0, 7, body.len() - 1, body.len() + 1, 21 << 20] {
            assert!(woff_to_sfnt(&woff(&packed, n)).is_none());
        }
        let valid = woff(&packed, body.len());
        let restored = woff_to_sfnt(&valid).unwrap();
        assert_eq!(&restored[28..28 + body.len()], &body[..]);
        assert_eq!(&restored[28 + body.len()..], &[0; 3]);
        assert_eq!(restored, woff_to_sfnt(&woff(&body, body.len())).unwrap());
        for len in 0..valid.len() {
            assert!(woff_to_sfnt(&valid[..len]).is_none());
        }
        for i in [8, 14, 16, 48, 52, 56] {
            let mut bad = valid.clone();
            bad[i] ^= 0x80;
            assert!(woff_to_sfnt(&bad).is_none());
        }
    }

    #[test]
    fn incomplete_symbols_do_not_prevent_local_playback() {
        for src in [
            "<symbol id=\"play\" viewBox=\"0 0 24 24\"/>",
            "<symbol id=\"play\" viewBox=\"0 0 24 24\"></symbol>",
            "<path id=\"play\" viewBox=\"0 0 24 24\"/>",
        ] {
            let sprite = Sprite::parse(format!("<svg>{src}<symbol id=\"empty\"/></svg>").as_bytes()).unwrap();
            assert!(sprite.svg("play", &HashMap::new()).is_none());
        }
    }

    #[test]
    fn only_valid_assets_replace_the_cache_and_cached_fonts_decode_once() {
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};
        static DECODED: AtomicUsize = AtomicUsize::new(0);
        fn counted(bytes: &[u8]) -> Option<Vec<u8>> {
            DECODED.fetch_add(1, Ordering::SeqCst);
            woff_to_sfnt(bytes)
        }
        let folder = tempfile::tempdir().unwrap();
        let mut cache = WebCache {
            dir: folder.path().to_owned(),
            http: Some(reqwest::blocking::Client::builder().no_proxy().timeout(Duration::from_secs(3)).build().unwrap()),
        };
        let path = "app/fonts/test.woff";
        let dir = folder.path().join("fonts");
        let file = dir.join("test.woff");
        let valid = woff(&[1, 2, 3], 3);
        for data in [b"wOFF".to_vec(), valid.clone()] {
            let accepted = data.len() > 4;
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            let origin = format!("http://{}", server.local_addr().unwrap());
            server.set_nonblocking(true).unwrap();
            let handle = std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(4);
                let mut stream = loop {
                    if let Ok((stream, _)) = server.accept() { break stream; }
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(5));
                };
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut request = [0; 1024];
                assert!(stream.read(&mut request).unwrap() > 0);
                write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", data.len()).unwrap();
                stream.write_all(&data).unwrap();
            });
            assert_eq!(cache.read_from(&origin, path, woff_to_sfnt).is_some(), accepted);
            handle.join().unwrap();
            if !accepted {
                assert!(!file.exists());
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(&file, b"incomplete").unwrap();
            }
        }
        assert_eq!(std::fs::read(&file).unwrap(), valid);
        assert_eq!(cache.read_from("", path, counted), woff_to_sfnt(&valid));
        assert_eq!(DECODED.load(Ordering::SeqCst), 1);
        assert_eq!(dir.read_dir().unwrap().count(), 1);
        assert!(bounded_read(std::io::repeat(0)).is_none());
    }

    #[test]
    fn sprite_resolves_symbols_by_exact_id_and_guards_recursive_variables() {
        let data = br##"<svg><clipPath id="crop"><rect width="8" height="8"/></clipPath>
            <symbol data-id="item" id="item-large" viewBox="0 0 32 32"><rect/></symbol>
            <symbol id="item" viewBox="0 0 12 12"><path fill="var(--a, #111)" clip-path="url(#crop)"/></symbol></svg>"##;
        let sprite = Sprite::parse(data).unwrap();
        let path = sprite.svg("item", &HashMap::new()).unwrap();
        assert!(path.contains("<clipPath") && path.contains("#111") && path.contains("0 0 12 12"));
        assert!(sprite.svg("missing", &HashMap::new()).is_none());
        assert!(sprite.svg("item", &HashMap::from([("--a", "var(--a)")])).is_none());
        assert!(Sprite::parse(b"<svg><symbol id=\"cut\"").is_none());
    }

    #[test]
    fn asar_fonts_and_sprite() {
        let Some(a) = Asar::open() else { return };
        let mut a = Source::Asar(a);
        let sfnt = a.read("app/fonts/YSText-Regular.woff", woff_to_sfnt).unwrap();
        assert_eq!(&sfnt[0..4], &[0, 1, 0, 0]);
        let s = Sprite::load(&mut a).unwrap();
        let svg = s.svg("addToPlaylist_xxs", &HashMap::new()).unwrap();
        assert!(svg.contains("<clipPath"));
    }
}
