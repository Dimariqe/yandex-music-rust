use crate::api::Track;
use crate::audio_decoder::flac32::{self, WideFlac};
use crate::player::TrackSequence;
use flac_codec::metadata::{Picture, PictureType, VorbisComment};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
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
    Standard(ProbeResult, u64, crate::audio_decoder::timeline::Metadata),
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
        let mut flac = WideFlac::new(stream, true).ok()?;
        flac.fill().ok()?;
        return Some(Probe::Wide(Box::new(flac)));
    }
    let timing = crate::audio_decoder::timeline::read(&mut stream).ok()?;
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
        .map(|input| Probe::Standard(input, meta.len(), timing))
}

fn embedded(meta: &MetadataRevision) -> Option<Vec<u8>> {
    meta.visuals()
        .iter()
        .filter(|v| !v.data.is_empty() && v.data.len() <= MAX_ART)
        .max_by_key(|v| v.usage == Some(symphonia::core::meta::StandardVisualKey::FrontCover))
        .map(|v| v.data.to_vec())
}

fn artwork(path: &Path) -> Option<Vec<u8>> {
    match probe(path)? {
        Probe::Standard(mut input, _, _) => input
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
    }
}

#[derive(Default)]
struct Tags {
    has_picture: bool,
    artist: Option<String>,
    album_artist: Option<String>,
    title: Option<String>,
    album: Option<String>,
    number: Option<u32>,
}

impl Tags {
    fn add(&mut self, meta: &MetadataRevision) {
        self.has_picture |= meta.visuals().iter().any(|v| !v.data.is_empty() && v.data.len() <= MAX_ART);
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

fn adts_frames(path: &Path, mut remaining: u64, stop: &AtomicBool) -> Option<u64> {
    let mut file = io::BufReader::with_capacity(64 << 10, File::open(path).ok()?);
    let mut samples = 0u64;
    use crate::audio_decoder::adts::{read_header, Block};
    while remaining >= 7 {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let (size, read) = match read_header(&mut file).ok()? {
            Some(Block::Tag(size)) => (size, 10),
            Some(Block::Audio(_, size)) => {
                samples = samples.checked_add(1024)?;
                (size, 7)
            }
            None => break,
        };
        remaining = remaining.checked_sub(size as u64)?;
        file.seek_relative((size - read) as i64).ok()?;
    }
    (samples > 0).then_some(samples)
}

fn details(mut input: Probe, path: &Path, stop: &AtomicBool) -> Option<(Tags, u64)> {
    let mut tags = Tags::default();
    let (input, size, timing) = match &mut input {
        Probe::Standard(input, size, timing) => (input, *size, *timing),
        Probe::Wide(flac) => {
            tags.has_picture = flac.metadata().get_all::<Picture>()
                .any(|p| !p.data.is_empty() && p.data.len() <= MAX_ART);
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
    let track = input
        .format
        .tracks()
        .iter()
        .find(|t| {
            symphonia::default::get_codecs()
                .get_codec(t.codec_params.codec)
                .is_some()
        })?;
    let params = &track.codec_params;
    let time_base = params.time_base;
    let frames = if params.codec == symphonia::core::codecs::CODEC_TYPE_AAC
        && params.extra_data.is_none()
        && params.n_frames.is_none()
    {
        Some(adts_frames(path, size, stop)?)
    } else {
        timing.frames(params, track.id)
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

fn local_track(path: PathBuf, root: &Path, stop: &AtomicBool) -> Option<Track> {
    let (tags, duration_ms) = details(probe(&path)?, &path, stop)?;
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
    track.folder_art_only = !tags.has_picture;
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

#[derive(PartialEq, Eq)]
struct FileEntry {
    path: PathBuf,
    stamp: Stamp,
}

#[derive(Default, PartialEq, Eq)]
pub(crate) struct FolderCovers {
    groups: HashMap<PathBuf, Arc<[FileEntry]>>,
}

pub(crate) struct Artwork {
    embedded: Option<Arc<PathBuf>>,
    files: Option<Arc<[FileEntry]>>,
}

impl Artwork {
    pub(crate) fn read<T>(&self, mut decode: impl FnMut(&[u8]) -> Option<T>) -> Option<T> {
        if let Some(img) = self.embedded.as_deref().and_then(|path| artwork(path))
            .and_then(|bytes| decode(&bytes))
        {
            return Some(img);
        }
        for file in self.files.as_deref()? {
            if !std::fs::symlink_metadata(&file.path)
                .is_ok_and(|m| m.is_file() && m.len() <= MAX_ART as u64)
            {
                continue;
            }
            let mut bytes = Vec::new();
            if File::open(&file.path)
                .and_then(|f| f.take(MAX_ART as u64 + 1).read_to_end(&mut bytes))
                .is_ok()
                && !bytes.is_empty()
                && bytes.len() <= MAX_ART
            {
                if let Some(img) = decode(&bytes) {
                    return Some(img);
                }
            }
        }
        None
    }
}

impl FolderCovers {
    pub(crate) fn for_track(&self, t: &Track) -> Option<Artwork> {
        let path = t.local.as_ref()?;
        let files = path.parent().and_then(|dir| self.groups.get(dir)).cloned();
        let embedded = (!t.folder_art_only).then(|| path.clone());
        (embedded.is_some() || files.is_some()).then_some(Artwork { embedded, files })
    }

    fn unchanged(&self, old: &Self) -> bool {
        self == old && self.groups.values().all(|album| album.iter().all(|item| item.stamp.modified.is_some()))
    }

    fn footprint(&self) -> usize {
        self.groups.iter().map(|(dir, files)| {
            std::mem::size_of::<(PathBuf, Arc<[FileEntry]>)>() + dir.capacity()
                + std::mem::size_of_val(&**files) + files.iter().map(|f| f.path.capacity()).sum::<usize>()
        }).sum()
    }
}

fn cover_rank(path: &Path) -> Option<usize> {
    let name = path.file_name()?.to_str()?;
    ["cover.jpg", "cover.jpeg", "cover.png", "cover.webp", "folder.jpg", "folder.jpeg", "folder.png", "folder.webp"]
        .iter().position(|v| v.eq_ignore_ascii_case(name))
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

fn files(root: &Path, stop: &AtomicBool) -> Result<(Vec<FileEntry>, FolderCovers, usize), String> {
    let mut covers = FolderCovers::default();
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
        let start = entries.len();
        let mut pictures = Vec::new();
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
            } else if kind.is_file() {
                if !supported(&path) {
                    if let Some(rank) = cover_rank(&path) {
                        if let Ok(meta) = item.metadata() {
                            if (1..=MAX_ART as u64).contains(&meta.len()) {
                                let stamp = Stamp { bytes: meta.len(), modified: meta.modified().ok() };
                                pictures.push((rank, FileEntry { path, stamp }));
                            }
                        }
                    }
                    continue;
                }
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
        if entries.len() > start && !pictures.is_empty() {
            pictures.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.path.cmp(&b.1.path)));
            covers.groups.insert(dir, pictures.into_iter().map(|(_, f)| f).collect());
        }
    }
    entries.sort_unstable_by(|a, b| {
        b.stamp
            .modified
            .cmp(&a.stamp.modified)
            .then_with(|| a.path.cmp(&b.path))
    });
    Ok((entries, covers, skipped))
}

fn search_char(c: char) -> char {
    match c {
        'ё' => 'е',
        c if c.is_alphanumeric() => c,
        _ => ' ',
    }
}

fn normalized(text: &str) -> String {
    text.to_lowercase().chars().map(search_char).collect()
}

#[derive(Clone)]
struct Details {
    stamp: Stamp,
    keywords: Arc<str>,
}

impl Details {
    fn new(t: &Track, relative: &Path, stamp: Stamp) -> Self {
        let path = relative.to_string_lossy();
        let fields = [
            t.artists.as_str(),
            t.title.as_str(),
            t.album_title.as_str(),
            t.version.as_str(),
            path.as_ref(),
        ];
        let mut words = String::with_capacity(fields.iter().map(|s| s.len() + 1).sum());
        for field in fields {
            words.extend(field.to_lowercase().chars().map(search_char));
            words.push('\0');
        }
        Self {
            stamp,
            keywords: words.into(),
        }
    }

    fn fields(&self) -> (&str, &str, &str) {
        let mut parts = self.keywords.split('\0');
        let mut next = || parts.next().unwrap_or_default();
        (next(), next(), next())
    }
}

#[derive(Clone, Default)]
pub(crate) struct Catalog {
    pub(crate) root: PathBuf,
    pub(crate) tracks: Arc<[Track]>,
    details: Arc<[Details]>,
    orders: Arc<[OnceLock<Arc<[usize]>>; 2]>,
    footprint: usize,
    pub(crate) retains_artwork: bool,
    pub(crate) covers: Arc<FolderCovers>,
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
            } else if extra > 0 && local_track(entry.path.clone(), &self.root, stop).is_none() {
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
        let (entries, folders, mut skipped) = files(&root, stop)?;
        let same_covers = old.root == root && folders.unchanged(&old.covers);
        let covers = if same_covers { old.covers.clone() } else { Arc::new(folders) };
        let count = entries.len();
        if old.root == root && old.unchanged(&entries, stop)? {
            check(stop)?;
            return Ok(Self {
                skipped: skipped + count - old.tracks.len(),
                retains_artwork: same_covers,
                covers,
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
            } else if let Some(t) = local_track(path, &root, stop) {
                let relative = t
                    .local
                    .as_ref()
                    .and_then(|p| p.strip_prefix(&root).ok())
                    .unwrap_or_else(|| Path::new(""));
                let detail = Details::new(&t, relative, stamp);
                (t, detail)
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
            retains_artwork: same_covers && reused == old.tracks.len(),
            covers,
            root,
            tracks: tracks.into(),
            details: details.into(),
            orders: Default::default(),
            footprint,
            skipped,
            bytes,
        })
    }

    pub(crate) fn cacheable(&self, lite: bool) -> bool {
        let extra: usize = self
            .orders
            .iter()
            .filter_map(OnceLock::get)
            .map(|order| std::mem::size_of_val(order.as_ref()))
            .sum();
        self.footprint
            .saturating_add(self.covers.footprint())
            .saturating_add(extra)
            <= if lite { 3 << 20 } else { 12 << 20 }
    }

    pub(crate) fn select(&self, query: &str, order: i32) -> TrackSequence {
        let query = normalized(query);
        let tokens: Vec<_> = query.split_whitespace().take(32).collect();
        let cache = match order {
            1 => Some(&self.orders[0]),
            2 => Some(&self.orders[1]),
            _ => None,
        };
        let tracks = self.tracks.clone();
        let matches: Vec<_> = if tokens.is_empty() {
            Vec::new()
        } else {
            self.details
                .iter()
                .map(|detail| tokens.iter().all(|word| detail.keywords.contains(word)))
                .collect()
        };
        let count = matches.iter().filter(|&&b| b).count();
        let full = matches.is_empty() || count == matches.len();
        if full && cache.is_none() {
            return tracks.into();
        }
        let indices = 0..tracks.len();
        if let Some(cache) =
            cache.filter(|c| full || count >= tracks.len() / 4 || c.get().is_some())
        {
            let sorted = cache.get_or_init(|| {
                let mut all: Vec<_> = indices.collect();
                self.sort(&mut all, order);
                all.into()
            });
            let order = if full {
                sorted.clone()
            } else {
                sorted.iter().copied().filter(|&i| matches[i]).collect()
            };
            return TrackSequence::ordered(tracks, order);
        }
        let mut selected: Vec<_> = indices.filter(|&i| matches[i]).collect();
        if cache.is_some() {
            self.sort(&mut selected, order);
        }
        TrackSequence::ordered(tracks, selected.into())
    }

    fn sort(&self, indices: &mut [usize], order: i32) {
        if order == 1 {
            indices.sort_by_cached_key(|&i| {
                let (artist, title, _) = self.details[i].fields();
                (artist, title)
            });
        } else {
            indices.sort_by_cached_key(|&i| {
                let t = &self.tracks[i];
                let (_, title, album) = self.details[i].fields();
                (
                    t.local.as_deref().and_then(|p| p.parent()),
                    album,
                    t.position.unwrap_or(u32::MAX),
                    title,
                )
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_track(path: PathBuf, root: &Path) -> Option<Track> {
        super::local_track(path, root, &AtomicBool::new(false))
    }

    #[test]
    fn adts_duration_counts_frames_instead_of_extrapolating_the_bitrate() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("Запись.aac");
        std::fs::write(&path, crate::audio_decoder::test_aac()).unwrap();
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
        bytes.extend(crate::audio_decoder::test_aac());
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

    #[test]
    fn old_mpeg_aac_is_listed_and_seeks_to_the_same_audio() {
        use rodio::Source;
        let dir = tempfile::tempdir().unwrap();
        let data = crate::audio_decoder::test_aac();
        let mut old = data.clone();
        let mut pos = 0;
        while pos < old.len() {
            old[pos + 1] = 0xf9;
            pos += (usize::from(old[pos + 3] & 3) << 11)
                | (usize::from(old[pos + 4]) << 3)
                | usize::from(old[pos + 5] >> 5);
        }
        let path = dir.path().join("MPEG-2.aac");
        std::fs::write(&path, old).unwrap();
        let t = local_track(path.clone(), dir.path()).unwrap();
        assert_eq!(t.duration_ms, 416);
        let mut standard = crate::audio_decoder::Decoder::new(io::Cursor::new(data)).unwrap();
        let mut legacy = crate::audio_decoder::Decoder::new(File::open(path).unwrap()).unwrap();
        for at in [0, 379, 73, 226, 0] {
            for source in [&mut standard, &mut legacy] {
                source.try_seek(std::time::Duration::from_millis(at)).unwrap();
            }
            let expected: Vec<_> = standard.by_ref().collect();
            assert_eq!(expected.len(), (416 - at) as usize * 32);
            assert!(legacy.by_ref().eq(expected));
        }
    }

    #[test]
    fn old_mpeg_aac_skips_tags_between_packets_and_at_the_end() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("MPEG-2 с тегами.aac");
        let mut sample = crate::audio_decoder::test_aac();
        sample[1] = 0xf9;
        for packet in sample[28..].as_chunks_mut::<11>().0 {
            packet[1] = 0xf9;
        }
        let mut data = sample.clone();
        data.extend_from_slice(b"ID3\x04\x00\x00\x00\x00\x00\x03pad");
        data.extend_from_slice(&sample);
        data.extend_from_slice(b"TAG");
        data.extend([0; 125]);
        std::fs::write(&path, data).unwrap();
        let track = local_track(path.clone(), folder.path()).unwrap();
        assert_eq!(track.duration_ms, 832);
        let mut decoder = crate::audio_decoder::Decoder::new(File::open(&path).unwrap()).unwrap();
        assert_eq!(decoder.by_ref().count(), 26 * 1024);
        assert!(!decoder.failed());
    }

    #[test]
    fn long_adts_counts_each_packet_even_when_bitrate_changes() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("VBR.aac");
        let mut file = io::BufWriter::new(File::create(&path).unwrap());
        let audio = crate::audio_decoder::test_aac();
        for packet in [&audio[..28], &audio[28..39]] {
            let block = packet.repeat(4096);
            for _ in 0..80 {
                file.write_all(&block).unwrap();
            }
        }
        drop(file);
        assert!(path.metadata().unwrap().len() > MAX_PROBE as u64);
        assert!(adts_frames(&path, path.metadata().unwrap().len(), &AtomicBool::new(true)).is_none());
        assert_eq!(local_track(path, dir.path()).unwrap().duration_ms, 80 * 4096 * 2 * 32);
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
        assert!(std::ptr::eq(&lib.tracks[0], &lib.select("", 0)[0]));
        assert_eq!(lib.select("", 1)[0].title, "Белый");
        assert_eq!(lib.select("", 2)[0].title, "Жёлтый");
        assert_eq!(scan(dir.path()).select("желтый", 0)[0].id, t.id);
        let warm =
            Catalog::scan(dir.path().into(), &lib, &AtomicBool::new(false), |_, _| {}).unwrap();
        assert!(Arc::ptr_eq(&lib.tracks, &warm.tracks));
        assert!(Arc::ptr_eq(&lib.details, &warm.details));
        assert!(Arc::ptr_eq(&lib.orders, &warm.orders));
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
        assert!(!Arc::ptr_eq(&warm.orders, &changed.orders));
        assert_eq!(changed.select("", 1)[0].title, "Новая запись");
        assert_eq!(changed.skipped, 1);
        assert_eq!(changed.tracks.len(), 1);
        assert_eq!(changed.tracks[0].title, "Новая запись");
        assert_eq!(changed.tracks[0].id, t.id);
        assert_eq!(changed.bytes, first.metadata().unwrap().len());
    }

    #[test]
    fn search_tokens_use_delimited_normalized_metadata_even_with_empty_or_unusual_tags() {
        let stamp = Stamp { bytes: 42, modified: None };
        let mut t = Track::on_device(
            "test.flac".into(),
            "Звёзды — ΜΟΥΣΙΚΟΣ".into(),
            "Ёлка\0Иван İ".into(),
        );
        t.version = "Live '26".into();
        let detail = Details::new(&t, Path::new("Записи/СЕТ№2.flac"), stamp);
        assert_eq!(detail.fields(), (
            normalized(&t.artists).as_str(),
            normalized(&t.title).as_str(),
            "",
        ));
        let lib = Catalog {
            tracks: Arc::from([t]),
            details: Arc::from([detail]),
            ..Default::default()
        };
        for order in [0, 1, 2] {
            assert_eq!(lib.select("звеЗды Ёлка ИВАН live сет 26 2", order).len(), 1);
            assert!(lib.select("звездыберег", order).is_empty());
        }
    }

    #[test]
    fn search_and_both_sort_orders_share_the_same_records() {
        let dir = tempfile::tempdir().unwrap();
        for (i, title) in ["Море", "Берег", "Шум моря", "Север"].iter().enumerate()
        {
            std::fs::write(
                dir.path().join(format!("{i}.mp3")),
                tagged(title, (i + 1) as u32),
            )
            .unwrap();
        }
        let lib = scan(dir.path());
        let by_name = lib.select("группа", 1);
        let at_sea = lib.select("Мор", 2);
        assert_eq!(
            by_name.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(),
            ["Берег", "Море", "Север", "Шум моря"]
        );
        assert_eq!(
            at_sea.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(),
            ["Море", "Шум моря"]
        );
        assert!(std::ptr::eq(&by_name[1], &at_sea[0]));
        assert!(std::ptr::eq(&by_name[3], &at_sea[1]));
        assert!(at_sea.get(at_sea.len()).is_none());
        assert_eq!(lib.select("Мор", 0).len(), 2);
        assert!(lib.select("ничего", 1).is_empty());
    }

    #[test]
    fn album_cover_changes_invalidate_only_artwork() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let refresh = |old: &Catalog| {
            Catalog::scan(base.to_owned(), old, &AtomicBool::new(false), |_, _| {}).unwrap()
        };
        std::fs::write(base.join("one.mp3"), mp3()).unwrap();
        let initial = scan(base);
        let path = base.join("Cover.JPG");
        std::fs::write(&path, [1; 32]).unwrap();
        let added = refresh(&initial);
        assert!(Arc::ptr_eq(&initial.tracks, &added.tracks));
        assert!(!added.retains_artwork);
        assert!(refresh(&added).retains_artwork);
        std::fs::write(&path, [2; 54]).unwrap();
        let changed = refresh(&added);
        assert!(!changed.retains_artwork);
        std::fs::remove_file(path).unwrap();
        let removed = refresh(&changed);
        assert!(!removed.retains_artwork);
        assert!(refresh(&removed).retains_artwork);
        assert_eq!(removed.bytes, initial.bytes);
        assert_eq!(removed.skipped, 0);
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
