use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use symphonia::core::{
    codecs::{CodecParameters, CODEC_TYPE_AAC, CODEC_TYPE_MP3, CODEC_TYPE_VORBIS},
    io::{MediaSource, MediaSourceStream, ReadBytes, SeekBuffered},
};

#[derive(Clone, Copy)]
pub(crate) struct Edit {
    track: u32,
    start: u64,
    duration: u64,
    scale: u32,
}

struct Boxes<'a> {
    stream: &'a mut MediaSourceStream,
    remaining: usize,
}

impl Boxes<'_> {
    fn read<const N: usize>(&mut self, data: &Range<u64>) -> Option<[u8; N]> {
        let end = data.start.checked_add(N as u64)?;
        if end > data.end
            || end >= isize::MAX as u64
            || ((!self.stream.is_seekable() || self.stream.byte_len().is_none()) && end > 16384)
        {
            return None;
        }
        let at = self.stream.seek_buffered(data.start);
        if at != data.start {
            if at < data.start && data.start - at < 16384 {
                self.stream.ignore_bytes(data.start - at).ok()?;
            } else {
                self.stream.seek(SeekFrom::Start(data.start)).ok()?;
            }
        }
        let mut bytes = [0; N];
        self.stream.read_exact(&mut bytes).ok()?;
        Some(bytes)
    }

    fn find(&mut self, mut data: Range<u64>, kind: &[u8; 4]) -> Option<Range<u64>> {
        while data.start < data.end {
            self.remaining = self.remaining.checked_sub(1)?;
            let h = self.read::<8>(&data)?;
            let (prefix, size) = match u32::from_be_bytes(h[..4].try_into().ok()?) {
                0 => (8, data.end - data.start),
                1 => (
                    16,
                    u64::from_be_bytes(self.read(&(data.start + 8..data.end))?),
                ),
                n => (8, u64::from(n)),
            };
            if size < prefix || size > data.end - data.start {
                return None;
            }
            if &h[4..] == kind {
                return Some(data.start + prefix..data.start + size);
            }
            data.start += size;
        }
        None
    }

    fn inspect(&mut self) -> Option<Edit> {
        let all = 0..self.stream.byte_len().unwrap_or(u64::MAX);
        let movie = self.find(all, b"moov")?;
        let header = self.find(movie.clone(), b"mvhd")?;
        let mvhd = self.read::<24>(&header)?;
        let at = match mvhd[0] {
            0 => 12,
            1 => 20,
            _ => return None,
        };
        let scale = u32::from_be_bytes(mvhd[at..at + 4].try_into().ok()?);
        if scale == 0 {
            return None;
        }
        let mut rest = movie;
        for track in 0..32 {
            let item = self.find(rest.clone(), b"trak")?;
            rest.start = item.end;
            let media = self.find(item.clone(), b"mdia")?;
            let handler = self.find(media, b"hdlr")?;
            if &self.read::<12>(&handler)?[8..] != b"soun" {
                continue;
            }
            let edits = self.find(item, b"edts")?;
            let list = self.find(edits, b"elst")?;
            let header = self.read::<8>(&list)?;
            if header[4..] != 1u32.to_be_bytes() {
                return None;
            }
            let body = list.start + 8..list.end;
            let (duration, start, rate) = match header[0] {
                0 => {
                    let bytes = self.read::<12>(&body)?;
                    (
                        u64::from(u32::from_be_bytes(bytes[..4].try_into().ok()?)),
                        u64::try_from(i32::from_be_bytes(bytes[4..8].try_into().ok()?)).ok()?,
                        u32::from_be_bytes(bytes[8..].try_into().ok()?),
                    )
                }
                1 => {
                    let bytes = self.read::<20>(&body)?;
                    (
                        u64::from_be_bytes(bytes[..8].try_into().ok()?),
                        u64::try_from(i64::from_be_bytes(bytes[8..16].try_into().ok()?)).ok()?,
                        u32::from_be_bytes(bytes[16..].try_into().ok()?),
                    )
                }
                _ => return None,
            };
            return (rate == 1 << 16 && duration > 0).then_some(Edit {
                track,
                start,
                duration,
                scale,
            });
        }
        None
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Metadata {
    edit: Option<Edit>,
    cbr: Option<u64>,
    pub(super) adts: Option<[u8; 7]>,
}

impl Metadata {
    pub(crate) fn frames(self, p: &CodecParameters, id: u32) -> Option<u64> {
        if let Some(window) = bounds(p, id, self.edit) {
            return Some(window.end - window.start);
        }
        if p.codec == CODEC_TYPE_MP3 && p.delay.is_none() && p.padding.is_none() {
            if let Some(frames) = self
                .cbr
                .filter(|frames| p.n_frames.is_none_or(|n| n.abs_diff(*frames) <= 1152))
            {
                return Some(frames);
            }
        }
        p.n_frames
    }
}

fn mpeg(bytes: [u8; 4]) -> Option<(u64, u64, u64, u64)> {
    let v = (bytes[1] >> 3) & 3;
    if bytes[0] != 255 || bytes[1] & 0xe6 != 0xe2 || v == 1 {
        return None;
    }
    let kbps = if v == 3 {
        [
            0u64, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
        ]
    } else {
        [
            0u64, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0,
        ]
    }[usize::from(bytes[2] >> 4)];
    if kbps == 0 {
        return None;
    }
    let rate = *([44100u64, 48000, 32000].get(usize::from((bytes[2] >> 2) & 3))?)
        >> (if v == 3 {
            0
        } else if v == 2 {
            1
        } else {
            2
        });
    let samples = if v == 3 { 1152u64 } else { 576 };
    let frame = kbps * 125 * samples;
    Some((
        samples,
        frame,
        rate,
        frame / rate + u64::from((bytes[2] >> 1) & 1),
    ))
}

fn cbr(scan: &mut Boxes<'_>, head: [u8; 10]) -> Option<u64> {
    let len = scan.stream.byte_len()?;
    let at = crate::tags::existing_id3_len(&head) as u64;
    if at > 16384 || (at == 0 && head[0] != 255) {
        return None;
    }
    let first = scan.read::<64>(&(at..len))?;
    if first
        .windows(4)
        .any(|s| matches!(s, b"Xing" | b"Info" | b"VBRI"))
    {
        return None;
    }
    let (samples, bytes, rate, n) = mpeg(first[..4].try_into().ok()?)?;
    let scaled = len.checked_sub(at)?.checked_mul(rate)?;
    let count = scaled.checked_add(bytes / 2)? / bytes;
    if count < 2 || scaled.abs_diff(count.checked_mul(bytes)?) >= rate {
        return None;
    }
    let mut pos = at + n;
    for _ in 1..count.min(6) {
        let (s, b, r, n) = mpeg(scan.read::<4>(&(pos..len))?)?;
        if (s, b, r) != (samples, bytes, rate) {
            return None;
        }
        pos = pos.checked_add(n)?;
    }
    count.checked_mul(samples)
}

pub(crate) fn read(stream: &mut MediaSourceStream) -> io::Result<Metadata> {
    let mut scan = Boxes {
        stream,
        remaining: 128,
    };
    let mut m = Metadata::default();
    if let Some(first) = scan.read::<10>(&(0..10)) {
        if &first[4..8] == b"ftyp" {
            m.edit = scan.inspect();
        } else {
            let offset = crate::tags::existing_id3_len(&first) as u64;
            if first[0] == 255 || offset > 0 {
                let end = scan.stream.byte_len().unwrap_or(u64::MAX);
                m.adts = scan
                    .read::<7>(&(offset..end))
                    .filter(|h| super::adts::packet_len(h).is_some());
                if m.adts.is_none() {
                    m.cbr = cbr(&mut scan, first);
                }
            }
        }
    }
    if stream.seek_buffered(0) != 0 {
        stream.rewind()?;
    }
    Ok(m)
}

fn bounds(p: &CodecParameters, id: u32, edit: Option<Edit>) -> Option<Range<u64>> {
    let n = p.n_frames?;
    if n == 0 {
        return None;
    }
    let time = p.time_base?;
    if time.numer != 1
        || time.denom == 0
        || p.start_ts != 0
        || p.sample_rate.is_some_and(|r| r != time.denom)
    {
        return None;
    }
    let padding = u64::from(p.padding.unwrap_or(0));
    let delay = u64::from(p.delay.unwrap_or(0));
    let clip = match p.codec {
        CODEC_TYPE_MP3 if delay > 0 || padding > 0 => delay..n.checked_sub(padding)?,
        CODEC_TYPE_VORBIS => 0..n.checked_sub(delay + padding)?,
        CODEC_TYPE_AAC if p.extra_data.is_some() => {
            if let Some(e) = edit.filter(|e| e.track == id) {
                let d = u128::from(e.scale);
                let len = (u128::from(e.duration) * u128::from(time.denom) + d / 2) / d;
                let end = e.start.saturating_add(u64::try_from(len).ok()?).min(n);
                if e.start > 8192 || n - end > 8192 {
                    return Some(0..n);
                }
                e.start..end
            } else {
                0..n
            }
        }
        _ => return None,
    };
    (clip.start < clip.end).then_some(clip)
}

pub(super) struct Window {
    bounds: Option<Range<u64>>,
    pub(super) samples: Range<usize>,
    next: u64,
    vorbis: bool,
}

impl Window {
    pub(super) fn new(p: &CodecParameters, id: u32, meta: Metadata) -> Self {
        Self {
            bounds: bounds(p, id, meta.edit),
            samples: 0..0,
            next: 0,
            vorbis: p.codec == CODEC_TYPE_VORBIS,
        }
    }

    pub(super) fn seek(&mut self, target: u64) -> u64 {
        self.next = 0;
        target.saturating_add(self.bounds.as_ref().map_or(0, |b| b.start))
    }

    pub(super) fn preroll(&self, remaining: Option<std::time::Duration>) -> u64 {
        if self.vorbis && remaining.is_some_and(|r| r.as_millis() <= 2200) {
            2200
        } else {
            200
        }
    }

    pub(super) fn select(&mut self, ts: u64, len: usize) -> (u64, usize, usize) {
        let at = if self.vorbis { self.next.max(ts) } else { ts };
        self.next = at.saturating_add(len as u64);
        let (first, last) = self.bounds.as_ref().map_or((0, len), |b| {
            (
                b.start.saturating_sub(at).min(len as u64) as usize,
                b.end.saturating_sub(at).min(len as u64) as usize,
            )
        });
        (at, first, last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_decoder::Decoder;
    use rodio::Source;
    use std::{io::Cursor, time::Duration};

    fn mp3(tag: bool) -> Vec<u8> {
        let mut frame = vec![0u8; 384];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x94, 0x00]);
        let mut data = Vec::new();
        if tag {
            let mut first = frame.clone();
            first[36..40].copy_from_slice(b"Info");
            first[40..44].copy_from_slice(&1u32.to_be_bytes());
            first[44..48].copy_from_slice(&4u32.to_be_bytes());
            first[48..52].copy_from_slice(b"Lavc");
            first[69..72].copy_from_slice(&[0x24, 0x05, 0xdc]);
            data.extend(first);
        }
        data.extend(frame.repeat(4));
        data
    }

    #[test]
    fn mp3_padding_is_excluded_from_playback_seek_and_library_duration() {
        let dir = tempfile::tempdir().unwrap();
        for (tag, frames) in [(true, 2532), (false, 4608)] {
            let data = mp3(tag);
            let path = dir.path().join(if tag { "tag.mp3" } else { "plain.mp3" });
            std::fs::write(path, &data).unwrap();
            let audio = || Decoder::new(Cursor::new(data.clone())).unwrap();
            let source = audio();
            assert_eq!(
                source.total_duration(),
                Some(Duration::from_secs_f64(f64::from(frames) / 48000.))
            );
            assert_eq!(source.count(), frames as usize * 2);
            for offset in [1, 47, 576, 1152, frames - 1] {
                let pos = Duration::from_secs_f64(f64::from(offset) / 48000.);
                let mut a = audio();
                a.try_seek(pos).unwrap();
                assert_eq!(a.count(), 2 * (frames - offset) as usize);
                let mut b = audio();
                b.seek_from_start(pos).unwrap();
                assert_eq!(b.count(), 2 * (frames - offset) as usize);
            }
        }
        let catalog = crate::downloads::Catalog::scan(
            dir.path().to_owned(),
            &Default::default(),
            &Default::default(),
            |_, _| {},
        )
        .unwrap();
        let mut durations: Vec<_> = catalog.tracks.iter().map(|t| t.duration_ms).collect();
        durations.sort_unstable();
        assert_eq!(durations, [53, 96]);
    }

    fn atom(tag: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = ((data.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend(tag);
        out.extend(data);
        out
    }

    fn movie(v: u8, rate: u32, at: i64, edits: u32, leading_media: bool) -> Vec<u8> {
        let mut mvhd = [0; 32];
        mvhd[0] = v;
        let pos = if v == 1 { 20 } else { 12 };
        mvhd[pos..pos + 4].copy_from_slice(&1000u32.to_be_bytes());
        let mut elst = vec![v, 0, 0, 0];
        elst.extend(edits.to_be_bytes());
        if v == 1 {
            elst.extend(2000u64.to_be_bytes());
            elst.extend(at.to_be_bytes());
        } else {
            elst.extend(2000u32.to_be_bytes());
            elst.extend((at as i32).to_be_bytes());
        }
        elst.extend(rate.to_be_bytes());
        let mut data = atom(b"ftyp", b"isom");
        if leading_media {
            data.extend(atom(b"mdat", &vec![0; 96000]));
        }
        let video = atom(b"mdia", &atom(b"hdlr", b"\0\0\0\0\0\0\0\0vide"));
        let sound = atom(b"mdia", &atom(b"hdlr", b"\0\0\0\0\0\0\0\0soun"));
        let audio = atom(
            b"trak",
            &[atom(b"edts", &atom(b"elst", &elst)), sound].concat(),
        );
        data.extend(atom(
            b"moov",
            &[atom(b"mvhd", &mvhd), atom(b"trak", &video), audio].concat(),
        ));
        data
    }

    fn inspect(data: Vec<u8>) -> Metadata {
        let mut stream =
            MediaSourceStream::new(Box::new(Cursor::new(data.clone())), Default::default());
        let meta = read(&mut stream).unwrap();
        let mut restored = Vec::new();
        stream.read_to_end(&mut restored).unwrap();
        assert_eq!(restored, data);
        meta
    }

    #[test]
    fn edit_applies_only_to_the_right_audio_track_at_normal_speed() {
        let mut p = CodecParameters::new();
        p.for_codec(CODEC_TYPE_AAC)
            .with_time_base(symphonia::core::units::TimeBase::new(1, 48000))
            .with_n_frames(97280)
            .with_extra_data(Box::from([1, 2]));
        for v in [0, 1] {
            for tail in [false, true] {
                let meta = inspect(movie(v, 1 << 16, 1024, 1, tail));
                assert_eq!(meta.frames(&p, 1), Some(96000));
                assert_eq!(meta.frames(&p, 0), Some(97280));
                let mut window = Window::new(&p, 1, meta);
                assert_eq!(window.seek(47999), 49023);
                assert_eq!(window.select(0, 1024), (0, 1024, 1024));
                assert_eq!(window.select(96256, 1024), (96256, 0, 768));
            }
            for (rate, start, count) in [(1 << 16, -1, 1), (1 << 16, 1024, 2), (1 << 15, 1024, 1)] {
                assert!(inspect(movie(v, rate, start, count, false)).edit.is_none());
            }
        }
    }

    #[test]
    fn incomplete_edits_preserve_the_stream_and_cannot_expand_the_timeline() {
        let data = movie(1, 1 << 16, 1024, 1, false);
        for len in 0..data.len() {
            let meta = inspect(data[..len].to_vec());
            assert!(meta.edit.is_none());
        }
        let mut d = atom(b"ftyp", b"isom");
        d.extend(1u32.to_be_bytes());
        d.extend(b"moov");
        d.extend(u64::MAX.to_be_bytes());
        assert!(inspect(d).edit.is_none());
        let mut p = CodecParameters::new();
        p.for_codec(CODEC_TYPE_MP3)
            .with_time_base(symphonia::core::units::TimeBase::new(1, 44100))
            .with_n_frames(1152)
            .with_padding(2000)
            .with_delay(1105);
        assert!(bounds(&p, 0, None).is_none());
    }

    #[test]
    fn vorbis_last_page_cannot_move_the_audio_clock_backwards() {
        let mut p = CodecParameters::new();
        p.for_codec(CODEC_TYPE_VORBIS)
            .with_time_base(symphonia::core::units::TimeBase::new(1, 48000))
            .with_n_frames(2351);
        let mut w = Window::new(&p, 0, Default::default());
        assert_eq!(w.select(0, 1024), (0, 0, 1024));
        assert_eq!(w.select(303, 1024), (1024, 0, 1024));
        assert_eq!(w.select(1327, 1024), (2048, 0, 303));
        assert_eq!(w.seek(0), 0);
        assert_eq!(w.select(0, 1024), (0, 0, 1024));
    }
}
