use crate::api::Track;
use crate::audio_decoder::flac32::{self, WideFlac};
use flac_codec::metadata::{Picture, PictureType, VorbisComment};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::SystemTime;
use symphonia::core::{
    io::{MediaSource, MediaSourceStream},
    meta::{Limit, MetadataOptions, MetadataRevision, StandardTagKey as Key},
    probe::{Hint, ProbeResult},
};

const MAX_PROBE: usize = 12 << 20;
const MAX_ART: usize = 8 << 20;

struct ProbeFile {
    file: File,
    size: u64,
    remaining: usize,
}

impl MediaSource for ProbeFile {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.size)
    }
}

impl Read for ProbeFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(self.remaining);
        let read = self.file.read(&mut buf[..n])?;
        self.remaining -= read;
        Ok(read)
    }
}

impl Seek for ProbeFile {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.file.seek(from)
    }
}

enum Probe {
    Standard(ProbeResult, u64),
    Wide(Box<WideFlac>),
}

fn probe(path: &Path) -> Option<Probe> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() == 0 {
        return None;
    }
    let source = ProbeFile {
        file,
        size: meta.len(),
        remaining: MAX_PROBE,
    };
    let mut stream = MediaSourceStream::new(Box::new(source), Default::default());
    if flac32::detected(&mut stream).ok()? {
        let mut flac = WideFlac::new(stream).ok()?;
        flac.fill().ok()?;
        return Some(Probe::Wide(Box::new(flac)));
    }
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
        hint.with_extension(ext);
    }
    let options = MetadataOptions {
        limit_metadata_bytes: Limit::Maximum(MAX_PROBE),
        limit_visual_bytes: Limit::Maximum(MAX_ART),
    };
    crate::audio_decoder::adts::probe()
        .format(&hint, stream, &Default::default(), &options)
        .ok()
        .map(|input| Probe::Standard(input, meta.len()))
}

fn embedded(meta: &MetadataRevision) -> Option<Vec<u8>> {
    meta.visuals()
        .iter()
        .filter(|v| !v.data.is_empty() && v.data.len() <= MAX_ART)
        .max_by_key(|v| v.usage == Some(symphonia::core::meta::StandardVisualKey::FrontCover))
        .map(|v| v.data.to_vec())
}

pub(crate) fn artwork(path: &Path) -> Option<Vec<u8>> {
    let bytes = match probe(path)? {
        Probe::Standard(mut input, _) => input
            .metadata
            .get()
            .and_then(|m| m.current().and_then(embedded))
            .or_else(|| input.format.metadata().current().and_then(embedded)),
        Probe::Wide(flac) => flac
            .metadata()
            .get_all::<Picture>()
            .filter(|p| !p.data.is_empty() && p.data.len() <= MAX_ART)
            .max_by_key(|p| p.picture_type == PictureType::FrontCover)
            .map(|p| p.data.clone()),
    };
    if bytes.is_some() {
        return bytes;
    }
    let dir = path.parent()?;
    for name in ["cover.jpg", "cover.png", "folder.jpg", "folder.png"] {
        let p = dir.join(name);
        if std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file() && m.len() <= MAX_ART as u64) {
            let mut bytes = Vec::new();
            if File::open(&p)
                .and_then(|f| f.take(MAX_ART as u64 + 1).read_to_end(&mut bytes))
                .is_ok()
                && !bytes.is_empty()
                && bytes.len() <= MAX_ART
            {
                return Some(bytes);
            }
        }
    }
    None
}

#[derive(Default)]
struct Tags {
    artist: Option<String>,
    album_artist: Option<String>,
    title: Option<String>,
    album: Option<String>,
    number: Option<u32>,
}

impl Tags {
    fn add(&mut self, meta: &MetadataRevision) {
        for tag in meta.tags() {
            let Some(key) = tag.std_key else { continue };
            if matches!(
                key,
                Key::Artist | Key::AlbumArtist | Key::TrackTitle | Key::Album | Key::TrackNumber
            ) {
                self.assign(key, &tag.value.to_string());
            }
        }
    }

    fn assign(&mut self, key: Key, value: &str) {
        let slot = match key {
            Key::Artist => &mut self.artist,
            Key::AlbumArtist => &mut self.album_artist,
            Key::TrackTitle => &mut self.title,
            Key::Album => &mut self.album,
            Key::TrackNumber => {
                self.number = value.split('/').next().and_then(|s| s.trim().parse().ok());
                return;
            }
            _ => return,
        };
        if slot.is_none() {
            let value: String = value
                .chars()
                .filter(|c| !c.is_control())
                .take(512)
                .collect();
            if !value.trim().is_empty() {
                *slot = Some(value.trim().to_owned());
            }
        }
    }
}

fn file_label(stem: &str) -> (&str, &str, bool) {
    let suffix = " (без цензуры)";
    let base = stem.strip_suffix(suffix).unwrap_or(stem);
    let name = base
        .strip_suffix(']')
        .and_then(|s| s.rsplit_once(" ["))
        .filter(|(name, id)| {
            !name.is_empty() && !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit())
        })
        .map_or(base, |(name, _)| name);
    let (artist, title) = name
        .split_once(" — ")
        .or_else(|| name.split_once(" - "))
        .unwrap_or(("На устройстве", name));
    (artist, title, base != stem)
}

fn adts_frames(input: &mut ProbeResult, bytes: u64) -> Option<u64> {
    let mut frames = 0;
    let mut payload = 0;
    let estimate = bytes > MAX_PROBE as u64;
    while let Ok(packet) = input.format.next_packet() {
        frames = packet.ts().checked_add(packet.dur())?;
        payload += packet.buf().len() as u64 + 7;
        if estimate && payload >= 1 << 20 {
            break;
        }
    }
    if estimate {
        frames.checked_mul(bytes)?.checked_div(payload)
    } else {
        (frames > 0).then_some(frames)
    }
}

fn details(mut input: Probe) -> Option<(Tags, u64)> {
    let mut tags = Tags::default();
    let (input, size) = match &mut input {
        Probe::Standard(input, size) => (input, *size),
        Probe::Wide(flac) => {
            if let Some(fields) = flac.metadata().get::<VorbisComment>() {
                for (key, field) in [
                    (Key::Artist, "ARTIST"),
                    (Key::AlbumArtist, "ALBUMARTIST"),
                    (Key::TrackTitle, "TITLE"),
                    (Key::Album, "ALBUM"),
                    (Key::TrackNumber, "TRACKNUMBER"),
                ] {
                    if let Some(value) = fields.get(field) {
                        tags.assign(key, value);
                    }
                }
            }
            let ms = flac.duration().map_or(0, |time| time.as_millis() as u64);
            return Some((tags, ms));
        }
    };
    let params = &input
        .format
        .tracks()
        .iter()
        .find(|t| {
            symphonia::default::get_codecs()
                .get_codec(t.codec_params.codec)
                .is_some()
        })?
        .codec_params;
    let time_base = params.time_base;
    let frames = if params.codec == symphonia::core::codecs::CODEC_TYPE_AAC
        && params.extra_data.is_none()
        && params.n_frames.is_none()
    {
        Some(adts_frames(input, size)?)
    } else {
        params.n_frames
    };
    let duration_ms = time_base
        .zip(frames)
        .map(|(base, frames)| {
            let time = base.calc_time(frames);
            time.seconds
                .saturating_mul(1000)
                .saturating_add((time.frac * 1000.0).round() as u64)
        })
        .filter(|&n| n <= 31_536_000_000)
        .unwrap_or_default();
    if let Some(meta) = input.metadata.get() {
        if let Some(current) = meta.current() {
            tags.add(current);
        }
    }
    if let Some(meta) = input.format.metadata().current() {
        tags.add(meta);
    }
    Some((tags, duration_ms))
}

fn local_track(path: PathBuf, root: &Path) -> Option<Track> {
    let (tags, duration_ms) = details(probe(&path)?)?;
    let stem = path.file_stem()?.to_string_lossy();
    let (artist, title, replacement) = file_label(&stem);
    let artist = tags
        .artist
        .or(tags.album_artist)
        .unwrap_or_else(|| artist.to_owned());
    let title = tags.title.unwrap_or_else(|| title.to_owned());
    let album = tags.album.unwrap_or_else(|| {
        path.parent()
            .filter(|p| *p != root)
            .and_then(Path::file_name)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    let mut track = Track::on_device(path, title, artist);
    if replacement && !track.title.ends_with("(без цензуры)") {
        track.version = "без цензуры".to_owned();
    }
    track.album_title = album;
    track.position = tags.number;
    track.duration_ms = duration_ms;
    Some(track)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    modified: Option<SystemTime>,
    bytes: u64,
}

struct FileEntry {
    path: PathBuf,
    stamp: Stamp,
}

fn supported(p: &Path) -> bool {
    p.extension().and_then(|s| s.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "mp3" | "flac" | "m4a" | "aac" | "ogg" | "wav"
        )
    })
}

fn check(stop: &AtomicBool) -> Result<(), String> {
    if stop.load(Ordering::Acquire) {
        return Err("Отменено".into());
    }
    Ok(())
}

fn files(root: &Path, stop: &AtomicBool) -> Result<(Vec<FileEntry>, usize), String> {
    let mut pending = vec![(root.to_owned(), 0u8)];
    let mut entries = Vec::new();
    let mut skipped = 0;
    while let Some((dir, depth)) = pending.pop() {
        check(stop)?;
        let items = match std::fs::read_dir(&dir) {
            Ok(items) => items,
            Err(e) if depth == 0 && e.kind() == io::ErrorKind::NotFound => break,
            Err(_) if depth == 0 => {
                return Err("Нет доступа к папке. Проверьте путь и права доступа".into())
            }
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        for item in items {
            check(stop)?;
            let Ok(item) = item else {
                skipped += 1;
                continue;
            };
            if item.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let Ok(kind) = item.file_type() else {
                skipped += 1;
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            let path = item.path();
            if kind.is_dir() {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if item
                        .metadata()
                        .is_ok_and(|m| m.file_attributes() & 0x400 != 0)
                    {
                        continue;
                    }
                }
                if depth < 32 {
                    pending.push((path, depth + 1));
                } else {
                    skipped += 1;
                }
            } else if kind.is_file() && supported(&path) {
                let Ok(meta) = item.metadata() else {
                    skipped += 1;
                    continue;
                };
                if meta.len() == 0 {
                    skipped += 1;
                    continue;
                }
                entries.push(FileEntry {
                    path,
                    stamp: Stamp {
                        modified: meta.modified().ok(),
                        bytes: meta.len(),
                    },
                });
            }
        }
    }
    entries.sort_unstable_by(|a, b| {
        b.stamp
            .modified
            .cmp(&a.stamp.modified)
            .then_with(|| a.path.cmp(&b.path))
    });
    Ok((entries, skipped))
}

fn normalized(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|c| match c {
            'ё' => 'е',
            c if c.is_alphanumeric() => c,
            _ => ' ',
        })
        .collect()
}

#[derive(Clone)]
struct Details {
    stamp: Stamp,
    keywords: Arc<str>,
}

#[derive(Clone, Default)]
pub(crate) struct Catalog {
    pub(crate) root: PathBuf,
    pub(crate) tracks: Arc<[Track]>,
    details: Arc<[Details]>,
    footprint: usize,
    pub(crate) retains_artwork: bool,
    pub(crate) skipped: usize,
    pub(crate) bytes: u64,
}

impl Catalog {
    fn unchanged(&self, entries: &[FileEntry], stop: &AtomicBool) -> Result<bool, String> {
        let Some(mut extra) = entries.len().checked_sub(self.tracks.len()) else {
            return Ok(false);
        };
        if extra > self.skipped {
            return Ok(false);
        }
        let mut next = 0;
        for entry in entries {
            check(stop)?;
            if self.tracks.get(next).and_then(|t| t.local.as_deref()) == Some(&entry.path) {
                if entry.stamp.modified.is_none() || self.details[next].stamp != entry.stamp {
                    return Ok(false);
                }
                next += 1;
            } else if extra > 0 && local_track(entry.path.clone(), &self.root).is_none() {
                extra -= 1;
            } else {
                return Ok(false);
            }
        }
        Ok(extra == 0)
    }

    pub(crate) fn scan(
        root: PathBuf,
        old: &Self,
        stop: &AtomicBool,
        mut progress: impl FnMut(usize, usize),
    ) -> Result<Self, String> {
        let (entries, mut skipped) = files(&root, stop)?;
        let count = entries.len();
        if old.root == root && old.unchanged(&entries, stop)? {
            check(stop)?;
            return Ok(Self {
                skipped: skipped + count - old.tracks.len(),
                retains_artwork: true,
                ..old.clone()
            });
        }
        let cached: HashMap<_, _> = old
            .tracks
            .iter()
            .enumerate()
            .filter_map(|(i, t)| Some((t.local.as_deref()?.as_path(), i)))
            .collect();
        let mut tracks = Vec::with_capacity(count);
        let mut details = Vec::with_capacity(count);
        let mut bytes = 0u64;
        let mut footprint = 0usize;
        let mut reused = 0usize;
        let mut last = std::time::Instant::now();
        for (i, FileEntry { path, stamp }) in entries.into_iter().enumerate() {
            check(stop)?;
            if last.elapsed() >= std::time::Duration::from_millis(200) {
                progress(i, count);
                last = std::time::Instant::now();
            }
            let (track, detail) = if let Some(&j) = cached.get(path.as_path()).filter(|&&j| {
                root == old.root && stamp.modified.is_some() && old.details[j].stamp == stamp
            }) {
                reused += 1;
                (old.tracks[j].clone(), old.details[j].clone())
            } else if let Some(t) = local_track(path, &root) {
                let relative = t
                    .local
                    .as_ref()
                    .and_then(|p| p.strip_prefix(&root).ok())
                    .unwrap_or_else(|| Path::new(""));
                let keywords = normalized(&format!(
                    "{} {} {} {} {}",
                    t.artists,
                    t.title,
                    t.version,
                    t.album_title,
                    relative.display()
                ));
                (
                    t,
                    Details {
                        stamp,
                        keywords: keywords.into(),
                    },
                )
            } else {
                skipped += 1;
                continue;
            };
            footprint += std::mem::size_of::<Track>()
                + std::mem::size_of::<Details>()
                + std::mem::size_of::<PathBuf>()
                + track.title.capacity()
                + track.artists.capacity()
                + track.album_title.capacity()
                + track.version.capacity()
                + track.id.capacity()
                + track.local.as_ref().map_or(0, |p| p.capacity())
                + detail.keywords.len();
            tracks.push(track);
            details.push(detail);
            bytes = bytes.saturating_add(stamp.bytes);
        }
        check(stop)?;
        Ok(Self {
            retains_artwork: root == old.root && reused == old.tracks.len(),
            root,
            tracks: tracks.into(),
            details: details.into(),
            footprint,
            skipped,
            bytes,
        })
    }

    pub(crate) fn cacheable(&self, lite: bool) -> bool {
        self.footprint <= if lite { 3 << 20 } else { 12 << 20 }
    }

    pub(crate) fn select(&self, query: &str, order: i32) -> Arc<[Track]> {
        let query = normalized(query);
        let tokens: Vec<_> = query.split_whitespace().take(32).collect();
        if tokens.is_empty() && order == 0 {
            return self.tracks.clone();
        }
        let mut tracks: Vec<_> = self
            .tracks
            .iter()
            .zip(self.details.iter())
            .filter(|(_, detail)| tokens.iter().all(|word| detail.keywords.contains(word)))
            .map(|(track, _)| track)
            .collect();
        match order {
            1 => tracks.sort_by_cached_key(|t| (normalized(&t.artists), normalized(&t.title))),
            2 => tracks.sort_by_cached_key(|t| {
                (
                    t.local
                        .as_deref()
                        .and_then(|p| p.parent())
                        .map(Path::to_owned),
                    normalized(&t.album_title),
                    t.position.unwrap_or(u32::MAX),
                    normalized(&t.title),
                )
            }),
            _ => {}
        }
        tracks.into_iter().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_aac() -> Vec<u8> {
        let mut data = b"\xff\xf1\x54\x40\x03\x9f\xfc\xde\x02\0Lavc63.24.100\0\0\0\x40\x0e".to_vec();
        data.extend(b"\xff\xf1\x54\x40\x01\x7f\xfc\0\0\x20\x07".repeat(12));
        data
    }

    #[test]
    fn adts_duration_counts_frames_instead_of_extrapolating_the_bitrate() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("Запись.aac");
        std::fs::write(&path, raw_aac()).unwrap();
        let t = local_track(path, folder.path()).unwrap();
        assert_eq!(t.duration_ms, 13 * 32);
    }

    #[test]
    fn short_adts_with_large_tags_supports_playback_and_seeking() {
        use rodio::Source;
        let mut bytes = crate::tags::id3(&crate::tags::Tags {
            title: &"Звук".repeat(60),
            artist: "Группа",
            album: "",
            year: None,
            track: None,
            cover: None,
        });
        bytes.extend(raw_aac());
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("Тест.aac");
        std::fs::write(&path, &bytes).unwrap();
        let t = local_track(path, folder.path()).unwrap();
        assert_eq!(t.duration_ms, 416);
        assert_eq!(t.title, "Звук".repeat(60));
        let mut audio = crate::audio_decoder::Decoder::new(std::io::Cursor::new(bytes)).unwrap();
        assert_eq!(audio.by_ref().count(), 13 * 1024);
        for at in [390, 40, 0, 200] {
            audio.try_seek(std::time::Duration::from_millis(at)).unwrap();
            assert_eq!(audio.by_ref().count(), (416 - at) as usize * 32);
        }
    }

    fn mp3() -> Vec<u8> {
        let mut frame = vec![0u8; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0]);
        frame.repeat(80)
    }

    fn tagged(title: &str, number: u32) -> Vec<u8> {
        let mut bytes = crate::tags::id3(&crate::tags::Tags {
            title,
            artist: "Группа",
            album: "Мой альбом",
            year: Some(2026),
            track: Some(number),
            cover: Some(b"\x89PNG\r\n\x1a\nabc"),
        });
        bytes.extend(mp3());
        bytes
    }

    fn scan(base: &Path) -> Catalog {
        Catalog::scan(
            base.to_owned(),
            &Catalog::default(),
            &AtomicBool::new(false),
            |_, _| {},
        )
        .unwrap()
    }

    #[test]
    fn wide_flac_keeps_its_tags_and_cover_and_requires_audio() {
        let dir = tempfile::tempdir().unwrap();
        let data = crate::audio_decoder::test_flac32();
        let file = dir.path().join("wide.flac");
        let blank = dir.path().join("empty.flac");
        let cover = b"\xff\xd8\xff\xe0\x00\x10JFIF\0";
        let tags = crate::tags::Tags {
            title: "Тишина",
            artist: "Группа",
            album: "Сборник",
            track: Some(2),
            year: Some(2026),
            cover: Some(cover),
        };
        let mut song = data[..42].to_vec();
        song[4] = 0;
        for (kind, body) in crate::tags::flac_blocks(&tags) {
            song.push(if kind == 6 { 128 | kind } else { kind });
            song.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
            song.extend_from_slice(&body);
        }
        std::fs::write(&blank, &song).unwrap();
        song.extend_from_slice(&data[42..]);
        std::fs::write(&file, song).unwrap();
        let lib = scan(dir.path());
        assert_eq!(lib.skipped, 1);
        let selected = lib.select("группа тишина сборник", 0);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].duration_ms, 30);
        assert_eq!(selected[0].position, Some(2));
        assert_eq!(artwork(&file).as_deref(), Some(cover.as_slice()));
    }

    #[test]
    fn scan_ignores_links_empty_files_and_hidden_items() {
        let d = tempfile::tempdir().unwrap();
        let base = d.path();
        std::fs::create_dir(base.join("folder")).unwrap();
        let file = base.join("folder/Artist — Track.MP3");
        std::fs::write(&file, mp3()).unwrap();
        for name in [".extra.wav", "notes.txt", "song.mp3.part"] {
            std::fs::write(base.join(name), b"x").unwrap();
        }
        std::fs::write(base.join("empty.flac"), []).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&file, base.join("link.mp3")).unwrap();
        let lib = scan(base);
        assert_eq!(lib.tracks.len(), 1);
        assert_eq!(lib.skipped, 1);
        assert_eq!(lib.select("ARTIST", 0).len(), 1);
        assert!(lib.select("nothing", 0).is_empty());
        let t = &lib.tracks[0];
        assert_eq!(t.artists, "Artist");
        assert_eq!(t.title, "Track");
        assert_eq!(t.album_title, "folder");
        assert!(t.id.starts_with("local-"));
        assert!(!t.id.contains("Artist"));
        let stop = AtomicBool::new(true);
        assert!(Catalog::scan(base.to_owned(), &lib, &stop, |_, _| {}).is_err());
    }

    #[test]
    fn tags_and_folder_search_survive_reopening_the_library() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Избранное");
        std::fs::create_dir(&folder).unwrap();
        let first = folder.join("z [23].mp3");
        std::fs::write(&first, tagged("Жёлтый", 1)).unwrap();
        std::fs::write(folder.join("a.mp3"), tagged("Белый", 2)).unwrap();
        std::fs::write(folder.join("bad.flac"), b"not a flac").unwrap();
        let lib = scan(dir.path());
        assert_eq!(lib.skipped, 1);
        assert_eq!(lib.tracks.len(), 2);
        let selected = lib.select("ЖЕЛТЫЙ группа альбом избранное", 0);
        assert_eq!(selected.len(), 1);
        let t = &selected[0];
        assert_eq!(t.local.as_deref(), Some(&first));
        assert_eq!(t.title, "Жёлтый");
        assert_eq!(t.artists, "Группа");
        assert_eq!(t.album_title, "Мой альбом");
        assert_eq!(t.position, Some(1));
        assert!(t.duration_ms > 1_000);
        assert_eq!(artwork(&first).unwrap(), b"\x89PNG\r\n\x1a\nabc");
        assert!(Arc::ptr_eq(&lib.tracks, &lib.select("", 0)));
        assert_eq!(lib.select("", 1)[0].title, "Белый");
        assert_eq!(lib.select("", 2)[0].title, "Жёлтый");
        assert_eq!(scan(dir.path()).select("желтый", 0)[0].id, t.id);
        let warm =
            Catalog::scan(dir.path().into(), &lib, &AtomicBool::new(false), |_, _| {}).unwrap();
        assert!(Arc::ptr_eq(&lib.tracks, &warm.tracks));
        assert!(Arc::ptr_eq(&lib.details, &warm.details));
        assert!(warm.cacheable(true));
        assert!(Arc::ptr_eq(
            &lib.details[0].keywords,
            &warm.details[0].keywords
        ));
        std::fs::write(&first, tagged("Новая запись", 3)).unwrap();
        std::fs::remove_file(folder.join("a.mp3")).unwrap();
        let changed =
            Catalog::scan(dir.path().into(), &warm, &AtomicBool::new(false), |_, _| {}).unwrap();
        assert!(!Arc::ptr_eq(&warm.tracks, &changed.tracks));
        assert_eq!(changed.skipped, 1);
        assert_eq!(changed.tracks.len(), 1);
        assert_eq!(changed.tracks[0].title, "Новая запись");
        assert_eq!(changed.tracks[0].id, t.id);
        assert_eq!(changed.bytes, first.metadata().unwrap().len());
    }

    #[test]
    fn new_files_keep_cached_artwork_and_replacing_a_song_invalidates_it() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let first = base.join("one.mp3");
        std::fs::write(&first, mp3()).unwrap();
        let initial = scan(base);
        let refresh = |old: &Catalog| {
            Catalog::scan(base.to_owned(), old, &AtomicBool::new(false), |_, _| {}).unwrap()
        };
        assert!(!initial.retains_artwork);
        assert!(refresh(&initial).retains_artwork);
        std::fs::write(base.join("two.mp3"), tagged("Два", 2)).unwrap();
        let added = refresh(&initial);
        assert!(added.retains_artwork);
        assert_eq!(added.tracks.len(), 2);
        std::fs::write(&first, tagged("Один", 1)).unwrap();
        let updated = refresh(&added);
        assert!(!updated.retains_artwork);
        assert!(refresh(&updated).retains_artwork);
        std::fs::remove_file(first).unwrap();
        assert!(!refresh(&updated).retains_artwork);
    }

    #[test]
    fn player_filename_keeps_version_and_distinguishes_replacements() {
        assert_eq!(
            file_label("Артист — Трек (Live) [132] (без цензуры)"),
            ("Артист", "Трек (Live)", true)
        );
        assert_eq!(
            file_label("A - Test [Original]"),
            ("A", "Test [Original]", false)
        );
        assert_eq!(
            file_label("Без артиста"),
            ("На устройстве", "Без артиста", false)
        );
    }
}
