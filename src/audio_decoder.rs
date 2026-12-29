pub(crate) mod adts;
pub(crate) mod timeline;
mod aac;
mod packet;
mod vorbis;
pub(crate) mod flac32;
use flac32::WideFlac;
use rodio::source::SeekError;
use rodio::Source;
use std::{sync::Arc, time::Duration};

#[derive(Clone)]
pub(crate) struct Intro {
    pcm: Arc<Vec<f32>>,
    offset: usize,
    end: usize,
    alignment: Option<crate::crossfade::Alignment>,
}

impl Intro {
    fn new(pcm: Vec<f32>) -> Self {
        Self { end: pcm.len(), pcm: Arc::new(pcm), offset: 0, alignment: None }
    }

    fn align(&mut self, rate: u32, channels: u16) {
        if let Some(alignment) = self.alignment.take() {
            let channels = usize::from(channels);
            self.offset = alignment.align(rate, self.offset / channels, self.pcm.len() / channels) * channels;
        }
    }

    pub(crate) fn sample(&mut self, rate: u32, channels: u16) -> Option<f32> {
        self.align(rate, channels);
        if self.offset >= self.end { return None; }
        let sample = self.pcm[self.offset];
        self.offset += 1;
        Some(sample)
    }
}

use symphonia::core::{
    audio::{AudioBufferRef, Channels, SampleBuffer},
    errors::{Error, Result},
    formats::{FormatReader, SeekMode, SeekTo},
    io::{MediaSource, MediaSourceStream},
    probe::Hint,
    units::TimeBase,
};

enum Frames {
    Packets {
        format: Box<dyn FormatReader>,
        codec: packet::PacketDecoder,
        track_id: u32,
        time_base: Option<TimeBase>,
        window: timeline::Window,
        samples: Option<SampleBuffer<f32>>,
    },
    Wide(Box<WideFlac>),
}

impl Frames {
    fn samples(&self) -> &[f32] {
        match self {
            Self::Packets { samples, window, .. } => samples.as_ref().map_or(&[], |buf| &buf.samples()[window.samples.clone()]),
            Self::Wide(audio) => &audio.samples,
        }
    }
}

fn repair_nonfinite(pcm: &mut [f32], channels: usize, rate: u32) -> bool {
    let Some(start) = pcm.iter().position(|x| !x.is_finite()) else {
        return true;
    };
    let limit = rate.div_ceil(1000) as usize;
    for i in start..pcm.len() {
        if pcm[i].is_finite() {
            continue;
        }
        let mut count = 1;
        while pcm
            .get(i + count * channels)
            .is_some_and(|s| !s.is_finite())
        {
            count += 1;
            if count > limit {
                return false;
            }
        }
        let left = i.checked_sub(channels).map(|p| pcm[p]);
        let right = pcm.get(i + count * channels).copied();
        let Some(a) = left.or(right) else {
            return false;
        };
        let b = right.unwrap_or(a);
        for n in 0..count {
            let t = (n + 1) as f64 / (count + 1) as f64;
            pcm[i + n * channels] = ((1.0 - t) * f64::from(a) + t * f64::from(b)) as f32;
        }
    }
    true
}

pub(crate) struct Decoder {
    frames: Frames,
    duration: Option<Duration>,
    offset: usize,
    rate: u32,
    channels: u16,
    layout: Option<Channels>,
    ended: bool,
    failed: bool,
    interrupt: Option<crate::stream::ReadCancel>,
    intro: Option<Intro>,
}

impl Decoder {
    pub fn new(input: impl MediaSource + 'static) -> Result<Self> {
        let mut stream = MediaSourceStream::new(Box::new(input), Default::default());
        let (frames, duration) = if flac32::detected(&mut stream)? {
            let wide = WideFlac::new(stream, false)?;
            let duration = wide.duration();
            (Frames::Wide(Box::new(wide)), duration)
        } else {
            let meta = timeline::read(&mut stream)?;
            let format = adts::probe().format(&Hint::new(), stream, &Default::default(), &Default::default())?.format;
            let (track, codec) = format.tracks().iter().find_map(|track| {
                let codec = packet::PacketDecoder::new(&track.codec_params, meta.adts).ok()?;
                Some((track, codec))
            }).ok_or(Error::Unsupported("no supported audio track"))?;
            let track_id = track.id;
            let time_base = track.codec_params.time_base;
            let window = timeline::Window::new(&track.codec_params, track_id, meta);
            let duration = time_base.zip(meta.frames(&track.codec_params, track_id)).map(|(base, n)| base.calc_time(n).into());
            (Frames::Packets { format, codec, track_id, time_base, window, samples: None }, duration)
        };
        let mut source = Self { frames, duration,
            offset: 0, rate: 0, channels: 0, layout: None, ended: false, failed:false, interrupt: None, intro: None };
        source.fill(None)?;
        Ok(source)
    }

    pub(crate) fn layout(&self) -> Option<Channels> {
        self.layout
    }

    pub(crate) fn take_interrupt(&mut self) -> Option<crate::stream::ReadCancel> {
        self.interrupt.take()
    }

    pub(crate) fn streaming(mut reader: crate::stream::Reader) -> Result<Self> {
        let interrupt = reader.pending_cancel();
        let mut decoder = Self::open_stream(reader)?;
        decoder.interrupt = interrupt;
        Ok(decoder)
    }

    fn open_stream(mut reader: crate::stream::Reader) -> Result<Self> {
        use std::io::{Read, Seek};
        if let Some(mut linear) = reader.sequential() {
            let mut header = [0; 8];
            linear.read_exact(&mut header)?;
            linear.rewind()?;
            if matches!(&header[..4], b"OggS" | b"fLaC") {
                return Self::new(linear);
            }
            if &header[4..] == b"ftyp" {
                match Self::new(linear) {
                    Err(Error::Unsupported(_)) => reader.ensure_length()?,
                    result => return result,
                }
            }
        }
        Self::new(reader)
    }

    pub(crate) fn seek_from_start(&mut self, time: Duration) -> std::result::Result<(), SeekError> {
        debug_assert!(self.offset == 0 && self.intro.is_none());
        let frames = (time.as_secs_f64() * f64::from(self.rate)).round() as usize;
        let channels = usize::from(self.channels);
        let first = self.frames.samples().len() / channels;
        if frames >= first + self.rate as usize / 5 {
            return self.try_seek(time);
        }
        let mut skip = frames * channels;
        while skip >= self.frames.samples().len() {
            skip -= self.frames.samples().len();
            self.fill(None).map_err(|e| SeekError::Other(Box::new(e)))?;
        }
        self.offset = skip;
        Ok(())
    }

    pub(crate) fn use_duration_hint(&mut self, millis: u64) {
        if self.duration.is_none() && millis > 0 {
            self.duration = Some(Duration::from_millis(millis));
        }
    }

    pub(crate) fn read_pcm(&mut self, mut count: usize, mut consume: impl FnMut(&[f32])) {
        if count == 0 {
            return;
        }
        if let Some(intro) = &mut self.intro {
            intro.align(self.rate, self.channels);
            let take = count.min(intro.end.saturating_sub(intro.offset));
            if take > 0 {
                consume(&intro.pcm[intro.offset..intro.offset + take]);
                intro.offset += take;
                count -= take;
            }
            if count == 0 {
                return;
            }
            self.intro = None;
        }
        while count > 0 && self.ready_samples() {
            let samples = &self.frames.samples()[self.offset..];
            let take = count.min(samples.len());
            consume(&samples[..take]);
            self.offset += take;
            count -= take;
        }
    }

    pub(crate) fn read_into(&mut self, dst: &mut [f32]) -> usize {
        let mut n = 0;
        self.read_pcm(dst.len(), |part| {
            dst[n..n + part.len()].copy_from_slice(part);
            n += part.len();
        });
        n
    }

    pub(crate) fn take_samples(&mut self, count: usize) -> Vec<f32> {
        let mut samples = Vec::with_capacity(count.min(131_072));
        self.read_pcm(count, |part| samples.extend_from_slice(part));
        samples
    }

    fn ready_samples(&mut self) -> bool {
        while self.offset >= self.frames.samples().len() {
            if self.ended {
                return false;
            }
            if let Err(err) = self.fill(None) {
                self.failed =
                    !matches!(err,Error::IoError(e) if e.kind()==std::io::ErrorKind::UnexpectedEof);
                self.ended = true;
                return false;
            }
        }
        true
    }

    pub(crate) fn prime(&mut self) {
        if self.intro.is_some() || self.ended { return; }
        let channels = usize::from(self.channels);
        let count = (self.rate as usize / 4).min(131_072 / channels) * channels;
        let pcm = self.take_samples(count);
        if !pcm.is_empty() {
            self.intro = Some(Intro::new(pcm));
        }
    }

    pub(crate) fn match_tempo(mut self, tempo: crate::crossfade::tempo::Tempo) -> Option<Self> {
        if self.channels > 2 || !(8_000..=96_000).contains(&self.rate) { return None; }
        let channels = usize::from(self.channels);
        let (frames, _) = tempo.frames(self.rate);
        let prefix = frames.checked_mul(channels)?;
        let lookahead = if tempo.ramp_offset.is_some() { self.rate as usize / 6 } else { 0 };
        let count = prefix.checked_add(lookahead * channels)?;
        let samples = self.take_samples(count);
        let mut intro = tempo.render_prefix(&samples, self.rate, channels)?;
        intro.extend_from_slice(&samples[prefix..]);
        self.intro = Some(Intro::new(intro));
        Some(self)
    }

    pub(crate) fn replace_intro(&mut self, mut pcm: Vec<f32>) {
        if let Some(intro) = &self.intro { pcm.extend_from_slice(&intro.pcm[intro.offset..]); }
        self.intro = Some(Intro::new(pcm));
    }

    pub(crate) fn skip_intro(&mut self, seconds: f32, alignment: crate::crossfade::Alignment) -> bool {
        let count = (seconds * self.rate as f32).round() as usize * usize::from(self.channels);
        let Some(intro) = &mut self.intro else { return false };
        if count >= intro.pcm.len()-intro.offset { return false; }
        intro.offset += count;
        intro.alignment = Some(alignment);
        true
    }

    pub(crate) fn take_head(&mut self) -> Option<Intro> {
        let intro = self.intro.as_mut()?;
        let mut head = intro.clone();
        let ahead = self.rate as usize / 5 * usize::from(self.channels);
        head.end = (head.offset + ahead).min(head.end);
        intro.offset = head.end;
        intro.alignment = None;
        Some(head)
    }

    pub(crate) fn preview_intro(&mut self, prepared: &Self) {
        self.intro.clone_from(&prepared.intro);
    }

    pub(crate) fn failed(&self)->bool {self.failed}

    fn fill(&mut self, target: Option<u64>) -> Result<()> {
        let (format, codec, track_id, time_base, window, samples) = match &mut self.frames {
            Frames::Wide(audio) => {
                audio.fill()?;
                self.rate = audio.rate();
                self.channels = audio.channels();
                self.offset = 0;
                return Ok(());
            }
            Frames::Packets { format, codec, track_id, time_base, window, samples } =>
                (format, codec, *track_id, *time_base, window, samples),
        };
        let mut errors = 0;
        loop {
            let packet = format.next_packet()?;
            if packet.track_id() != track_id { continue; }
            let pcm = match codec.decode(&packet) {
                Ok(pcm) => pcm,
                Err(Error::DecodeError(_)) if errors < 3 => { errors += 1; continue; }
                Err(err) => return Err(err),
            };
            let spec = *pcm.spec();
            let channels = spec.channels.count();
            if channels == 0 || spec.rate == 0 { return Err(Error::DecodeError("invalid audio format")); }
            let (at, first, last) = window.select(packet.ts(), pcm.frames());
            let skip = target.zip(time_base).map_or(0, |(ts, base)| {
                let delta = base.calc_time(ts.saturating_sub(at));
                ((delta.seconds as f64 + delta.frac) * f64::from(spec.rate)).round() as usize
            });
            if skip.max(first) >= last { continue; }
            if samples.as_ref().is_none_or(|buf| buf.capacity() < pcm.frames() * channels) {
                *samples = Some(SampleBuffer::new(pcm.capacity() as u64, spec));
            }
            let floating = matches!(pcm, AudioBufferRef::F32(_) | AudioBufferRef::F64(_));
            let buffer = samples.as_mut().unwrap();
            buffer.copy_interleaved_ref(pcm);
            window.samples = first * channels..last * channels;
            if floating
                && !repair_nonfinite(
                    &mut buffer.samples_mut()[window.samples.clone()],
                    channels,
                    spec.rate,
                )
            {
                window.samples = 0..0;
                self.offset = 0;
                return Err(Error::DecodeError("invalid floating point samples"));
            }
            self.rate = spec.rate;
            self.channels = channels as u16;
            self.layout = Some(spec.channels);
            self.offset = skip.saturating_sub(first) * channels;
            return Ok(());
        }
    }
}

impl Iterator for Decoder {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if let Some(intro) = &mut self.intro {
            if let Some(sample) = intro.sample(self.rate, self.channels) { return Some(sample); }
            self.intro = None;
        }
        if !self.ready_samples() {
            return None;
        }
        let sample = self.frames.samples()[self.offset];
        self.offset += 1;
        Some(sample)
    }
}

impl Source for Decoder {
    fn current_frame_len(&self) -> Option<usize> {
        if let Some(intro) = &self.intro { if intro.offset < intro.pcm.len() { return Some(intro.pcm.len() - intro.offset); } }
        self.frames.samples().len().checked_sub(self.offset).filter(|&n| n > 0)
    }
    fn channels(&self) -> u16 { self.channels }
    fn sample_rate(&self) -> u32 { self.rate }
    fn total_duration(&self) -> Option<Duration> { self.duration }

    fn try_seek(&mut self, position: Duration) -> std::result::Result<(), SeekError> {
        let channels = usize::from(self.channels);
        let channel = self.intro.as_ref().map_or(self.offset % channels, |intro| intro.offset % channels);
        let frame = Duration::from_secs_f64(1.0 / f64::from(self.rate));
        let position = self.duration.map_or(position, |d| position.min(d.saturating_sub(frame)));
        let map_err = |err| SeekError::Other(Box::new(err));
        let target = match &mut self.frames {
            Frames::Wide(audio) => {
                audio.seek(position).map_err(map_err)?;
                None
            }
            Frames::Packets { format, codec, track_id, time_base, window, .. } => {
                let target = time_base.filter(|t| t.numer > 0 && t.denom > 0).map(|base| {
                    let unit = u128::from(base.numer) * 1_000_000_000;
                    let ticks = position.as_nanos() * u128::from(base.denom);
                    ((ticks + unit / 2) / unit).min(u128::from(u64::MAX)) as u64
                });
                let from = if target.is_some() { position.saturating_sub(Duration::from_millis(window.preroll(self.duration.map(|d| d.saturating_sub(position))))) } else { position };
                let to = SeekTo::Time { time: from.into(), track_id: Some(*track_id) };
                let seek = format.seek(SeekMode::Accurate, to).map_err(map_err)?;
                codec.reset();
                Some(window.seek(target.unwrap_or(seek.required_ts)))
            }
        };
        self.intro = None;
        self.offset = self.frames.samples().len();
        self.ended = true;
        self.fill(target).map_err(map_err)?;
        self.ended = false;
        self.failed=false;
        self.offset += channel.min(usize::from(self.channels) - 1);
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn test_aac() -> Vec<u8> {
    let mut data = b"\xff\xf1\x54\x40\x03\x9f\xfc\xde\x02\0Lavc63.24.100\0\0\0\x40\x0e".to_vec();
    data.extend(b"\xff\xf1\x54\x40\x01\x7f\xfc\0\0\x20\x07".repeat(12));
    data
}

#[cfg(test)]
pub(crate) fn test_flac() -> [u8; 55] {
    [
        102, 76, 97, 67, 128, 0, 0, 34, 3, 114, 3, 114, 0, 0, 13, 0, 0, 13, 10, 196, 64,
        240, 0, 0, 3, 114, 181, 35, 186, 47, 68, 62, 176, 139, 132, 132, 186, 34, 35, 73,
        150, 104, 255, 248, 121, 8, 0, 3, 113, 14, 0, 0, 0, 1, 224,
    ]
}

#[cfg(test)]
pub(crate) fn test_flac32() -> [u8; 102] {
    [
        102, 76, 97, 67, 128, 0, 0, 34, 0, 160, 0, 160, 0, 0, 20, 0, 0,
        20, 3, 232, 3, 240, 0, 0, 1, 224, 83, 199, 102, 163, 170, 10, 10, 98,
        203, 241, 78, 200, 196, 180, 4, 132, 255, 248, 101, 174, 0, 159, 20, 0, 0,
        0, 0, 0, 0, 97, 35, 69, 103, 0, 40, 219, 255, 248, 101, 174, 1, 159,
        1, 0, 0, 0, 0, 0, 0, 154, 254, 220, 187, 0, 161, 181, 255, 248, 101,
        174, 2, 159, 62, 0, 0, 0, 0, 0, 0, 64, 80, 17, 35, 0, 201, 83,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use symphonia::core::codecs::{
        CODEC_TYPE_AAC, CODEC_TYPE_ALAC, CODEC_TYPE_FLAC, CODEC_TYPE_MP3, CODEC_TYPE_PCM_S16LE,
        CODEC_TYPE_VORBIS,
    };

    fn floating_wave(samples: &[f32]) -> Vec<u8> {
        let bytes = (samples.len() * 4) as u32;
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + bytes).to_le_bytes());
        wav.extend(b"WAVEfmt \x10\0\0\0\x03\0\x02\0");
        wav.extend(48000u32.to_le_bytes());
        wav.extend(384000u32.to_le_bytes());
        wav.extend(b"\x08\0\x20\0data");
        wav.extend(bytes.to_le_bytes());
        wav.extend(samples.iter().flat_map(|x| x.to_le_bytes()));
        wav
    }

    #[test]
    fn block_reads_preserve_channel_order_and_every_sample_across_the_intro_and_end() {
        let signal: Vec<_> = (0..63_578)
            .map(|i| (i % 500 - 250) as f32 / 320.0)
            .collect();
        for bytes in [
            floating_wave(&signal),
            test_flac32().to_vec(),
            test_aac(),
            test_flac().to_vec(),
        ] {
            let open = || Decoder::new(std::io::Cursor::new(bytes.clone())).unwrap();
            let original = open().collect::<Vec<_>>();
            assert!(!original.is_empty());
            for prefix in [false, true] {
                let mut decoder = open();
                let mut expected = Vec::new();
                if prefix {
                    decoder.prime();
                    decoder.replace_intro(vec![0.02, -0.75, 0.1, -0.1]);
                    expected.extend([0.02, -0.75, 0.1, -0.1]);
                }
                expected.extend_from_slice(&original);
                let mut got = Vec::new();
                assert_eq!(decoder.read_into(&mut []), 0);
                assert!(decoder.take_samples(0).is_empty());
                while let Some(sample) = decoder.next() {
                    got.push(sample);
                    let mut block = [f32::NAN; 273];
                    let n = decoder.read_into(&mut block);
                    assert!(block[n..].iter().all(|v| v.is_nan()));
                    got.extend_from_slice(&block[..n]);
                    got.extend(decoder.take_samples(1913));
                }
                assert_eq!(got.len(), expected.len());
                assert!(got
                    .iter()
                    .zip(&expected)
                    .all(|(a, b)| a.to_bits() == b.to_bits()));
                assert!(!decoder.failed());
                assert!(decoder.take_samples(11).is_empty());
                assert_eq!(decoder.read_into(&mut [0.0; 44]), 0);
            }
        }
    }

    #[test]
    fn block_reads_do_not_replay_a_failed_packet_or_mix_old_samples_after_seeking() {
        let mut signal = vec![0.1; 96_000];
        signal[48_000..64_000].fill(-0.2);
        signal[64_000..].fill(f32::NAN);
        let open = || Decoder::new(std::io::Cursor::new(floating_wave(&signal))).unwrap();
        let mut d = open();
        d.prime();
        let first = d.take_samples(37);
        assert!(first.iter().all(|&x| x == 0.1));
        d.try_seek(Duration::from_millis(512)).unwrap();
        let mut part = vec![f32::NAN; signal.len()];
        let n = d.read_into(&mut part);
        assert!(n > 0 && n <= 64_000 - 49_152);
        assert!(part[..n].iter().all(|&x| x == -0.2));
        assert!(part[n..].iter().all(|v| v.is_nan()));
        assert!(d.failed());
        assert_eq!(d.read_into(&mut part), 0);
        assert_eq!(d.next(), None);
        d.try_seek(Duration::ZERO).unwrap();
        assert_eq!(d.take_samples(87), vec![0.1; 87]);
        assert!(!d.failed());
    }

    #[test]
    fn short_nonfinite_samples_are_repaired_only_within_their_own_channel() {
        let data = [
            f32::NAN,
            -0.5,
            0.125,
            -0.25,
            f32::INFINITY,
            -0.125,
            f32::NEG_INFINITY,
            0.0,
            0.875,
            f32::NAN,
            1.125,
            0.5,
        ];
        let wav = floating_wave(&data);
        let mut audio = Decoder::new(std::io::Cursor::new(wav)).unwrap();
        let actual: Vec<_> = audio.by_ref().collect();
        assert_eq!(
            actual,
            [0.125, -0.5, 0.125, -0.25, 0.375, -0.125, 0.625, 0.0, 0.875, 0.25, 1.125, 0.5]
        );
        assert!(!audio.failed());
    }

    #[test]
    fn unusable_floating_audio_reports_a_decode_error_and_ends_the_frame() {
        let silent = floating_wave(&[f32::NAN; 512]);
        assert!(Decoder::new(std::io::Cursor::new(silent)).is_err());
        let mut input = vec![0.125; 96_000];
        input[64_000..].fill(f32::INFINITY);
        let mut audio = Decoder::new(std::io::Cursor::new(floating_wave(&input))).unwrap();
        let samples: Vec<_> = audio.by_ref().collect();
        assert!(!samples.is_empty() && samples.len() <= 64_000);
        assert!(samples.iter().all(|&x| x == 0.125));
        assert!(audio.failed());
        assert_eq!(audio.next(), None);
        assert_eq!(audio.current_frame_len(), None);
    }

    #[test]
    fn offline_formats_have_registered_decoders() {
        let registry = symphonia::default::get_codecs();
        for codec in [
            CODEC_TYPE_AAC, CODEC_TYPE_ALAC, CODEC_TYPE_FLAC, CODEC_TYPE_MP3,
            CODEC_TYPE_PCM_S16LE, CODEC_TYPE_VORBIS,
        ] {
            assert!(registry.get_codec(codec).is_some(), "{codec:?}");
        }
    }

    #[test]
    fn stereo_flac32_preserves_opposite_channels_and_sample_positions() {
        let data = test_flac32();
        let mut decoder = Decoder::new(std::io::Cursor::new(data.to_vec())).unwrap();
        assert_eq!((decoder.channels(), decoder.sample_rate()), (2, 16_000));
        assert_eq!(decoder.total_duration(), Some(Duration::from_millis(30)));
        let expected = [0x61234567, -0x65012345, 0x40501123].into_iter()
            .flat_map(|x| [x; 160])
            .flat_map(|x| [x, -x])
            .map(|s| s as f32 / 2147483648.0)
            .collect::<Vec<_>>();
        assert_eq!(decoder.by_ref().collect::<Vec<_>>(), expected);
        assert!(!decoder.failed());
        for millis in [18, 4, 29, 0, 10] {
            decoder.try_seek(Duration::from_millis(millis)).unwrap();
            assert!(decoder.by_ref().eq(expected[millis as usize * 32..].iter().copied()));
        }
        let mut damaged = data;
        damaged[84] ^= 1;
        let mut decoder = Decoder::new(std::io::Cursor::new(damaged.to_vec())).unwrap();
        assert!(decoder.by_ref().count() < expected.len());
        assert!(decoder.failed());
    }

    #[test]
    fn wide_flac_keeps_predictor_wider_than_the_final_sample() {
        let data = vec![
            102, 76, 97, 67, 128, 0, 0, 34, 0, 16, 0, 16, 0, 0, 0, 0, 0, 0, 3, 232,
            1, 240, 0, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            255, 248, 101, 14, 0, 15, 165, 20, 127, 255, 255, 8, 127, 255, 255, 188,
            2, 22, 120, 12, 6, 3, 1, 128, 192, 96, 48, 24, 12, 6, 3, 1, 128, 128, 70, 126,
        ];
        let mut decoder = Decoder::new(std::io::Cursor::new(data)).unwrap();
        let samples = [2_147_483_400, 2_147_483_580].into_iter()
            .chain((0..14).map(|i| 2_147_483_580 - i * (i + 1) / 2));
        assert!(decoder.by_ref().eq(samples.map(|s| s as f32 / 2147483648.0)));
        assert!(!decoder.failed());
    }

    #[test]
    fn wide_flac_keeps_metadata_bounded() {
        let mut header = test_flac32().to_vec();
        header[4] = 0;
        header.truncate(42);
        header.extend_from_slice(&[0x84, 0xff, 0xff, 0xff]);
        assert!(Decoder::new(std::io::Cursor::new(header)).is_err());
    }

    #[test]
    fn wav_seeks_round_to_a_frame_and_keep_the_pending_channel() {
        let mut bytes = b"RIFF".to_vec();
        bytes.extend(4132_u32.to_le_bytes());
        bytes.extend(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
        bytes.extend(44100_u32.to_le_bytes());
        bytes.extend(176400_u32.to_le_bytes());
        bytes.extend(b"\x04\0\x10\0data");
        bytes.extend(4096_u32.to_le_bytes());
        for i in 0..1024_i16 {
            bytes.extend(i.to_le_bytes());
            bytes.extend((-i).to_le_bytes());
        }
        let buf = crate::stream::Buf::receiving(bytes.clone(), bytes.len() as u64);
        let mut start = Decoder::streaming(buf.reader().sequential().unwrap()).unwrap();
        start.seek_from_start(Duration::from_millis(11)).unwrap();
        assert_eq!(start.next(), Some(485.0 / 32768.0));
        assert_eq!(start.next(), Some(-485.0 / 32768.0));
        let mut audio = Decoder::new(std::io::Cursor::new(bytes)).unwrap();
        for index in [10_i16, 15, 409, 1022, 1023, 0] {
            let at = Duration::from_secs_f64(f64::from(index) / 44100.0);
            audio.try_seek(at).unwrap();
            assert_eq!(audio.next(), Some(f32::from(index) / 32768.0));
            audio.try_seek(at).unwrap();
            assert_eq!(audio.next(), Some(-f32::from(index) / 32768.0));
        }
        audio.try_seek(Duration::from_secs(3)).unwrap();
        assert_eq!(audio.count(), 2);
    }

    #[test]
    fn downloaded_flac_reaches_the_last_sample() {
        let data = test_flac();
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("Проверка.flac");
        std::fs::write(&path, data).unwrap();
        let audio = crate::stream::Buf::local(&path).unwrap();
        let mut decoder = Decoder::new(audio.reader()).unwrap();
        assert_eq!(decoder.channels(), 1);
        assert_eq!(decoder.sample_rate(), 44_100);
        assert_eq!(decoder.total_duration(), Some(Duration::from_millis(20)));
        assert_eq!(decoder.by_ref().count(), 882);
        assert!(!decoder.failed());
    }
}
