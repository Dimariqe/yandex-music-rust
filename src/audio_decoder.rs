pub(crate) mod flac32;
use flac32::WideFlac;
use rodio::source::SeekError;
use rodio::Source;
use std::{sync::Arc, time::Duration};

#[derive(Clone)]
struct Intro {
    pcm: Arc<Vec<f32>>,
    offset: usize,
    alignment: Option<crate::crossfade::Alignment>,
}
use symphonia::core::{
    audio::SampleBuffer,
    codecs::Decoder as Codec,
    errors::{Error, Result},
    formats::{FormatReader, SeekMode, SeekTo},
    io::{MediaSource, MediaSourceStream},
    probe::Hint,
    units::TimeBase,
};

enum Frames {
    Packets {
        format: Box<dyn FormatReader>,
        codec: Box<dyn Codec>,
        track_id: u32,
        time_base: Option<TimeBase>,
        samples: Option<SampleBuffer<f32>>,
    },
    Wide(Box<WideFlac>),
}

impl Frames {
    fn samples(&self) -> &[f32] {
        match self {
            Self::Packets { samples, .. } => samples.as_ref().map_or(&[], |buf| buf.samples()),
            Self::Wide(audio) => &audio.samples,
        }
    }
}

pub(crate) struct Decoder {
    frames: Frames,
    duration: Option<Duration>,
    offset: usize,
    rate: u32,
    channels: u16,
    ended: bool,
    failed: bool,
    intro: Option<Intro>,
}

impl Decoder {
    pub fn new(input: impl MediaSource + 'static) -> Result<Self> {
        let mut stream = MediaSourceStream::new(Box::new(input), Default::default());
        let (frames, duration) = if flac32::detected(&mut stream)? {
            let wide = WideFlac::new(stream)?;
            let duration = wide.duration();
            (Frames::Wide(Box::new(wide)), duration)
        } else {
            let format = symphonia::default::get_probe().format(&Hint::new(), stream, &Default::default(), &Default::default())?.format;
            let (track, codec) = format.tracks().iter().find_map(|track| {
                let codec = symphonia::default::get_codecs().make(&track.codec_params, &Default::default()).ok()?;
                Some((track, codec))
            }).ok_or(Error::Unsupported("no supported audio track"))?;
            let track_id = track.id;
            let time_base = track.codec_params.time_base;
            let duration = time_base.zip(track.codec_params.n_frames).map(|(base, n)| base.calc_time(n).into());
            (Frames::Packets { format, codec, track_id, time_base, samples: None }, duration)
        };
        let mut source = Self { frames, duration,
            offset: 0, rate: 0, channels: 0, ended: false, failed:false, intro: None };
        source.fill(None)?;
        Ok(source)
    }

    pub(crate) fn use_duration_hint(&mut self, millis: u32) {
        if self.duration.is_none() && millis > 0 {
            self.duration = Some(Duration::from_millis(u64::from(millis)));
        }
    }

    pub(crate) fn match_tempo(mut self, tempo: crate::crossfade::tempo::Tempo) -> Option<Self> {
        if self.channels > 2 || !(8_000..=96_000).contains(&self.rate) { return None; }
        let channels = usize::from(self.channels);
        let (frames, _) = tempo.frames(self.rate);
        let prefix = frames.checked_mul(channels)?;
        let lookahead = if tempo.ramp_offset.is_some() { self.rate as usize / 6 } else { 0 };
        let count = prefix.checked_add(lookahead * channels)?;
        let samples: Vec<_> = self.by_ref().take(count).collect();
        let mut intro = tempo.render_prefix(&samples, self.rate, channels)?;
        intro.extend_from_slice(&samples[prefix..]);
        self.intro = Some(Intro { pcm: Arc::new(intro), offset: 0, alignment: None });
        Some(self)
    }

    pub(crate) fn replace_intro(&mut self, mut pcm: Vec<f32>) {
        if let Some(intro) = &self.intro { pcm.extend_from_slice(&intro.pcm[intro.offset..]); }
        self.intro = Some(Intro { pcm: Arc::new(pcm), offset: 0, alignment: None });
    }

    pub(crate) fn skip_intro(&mut self, seconds: f32, alignment: crate::crossfade::Alignment) -> bool {
        let count = (seconds * self.rate as f32).round() as usize * usize::from(self.channels);
        let Some(intro) = &mut self.intro else { return false };
        if count >= intro.pcm.len()-intro.offset { return false; }
        intro.offset += count;
        intro.alignment = Some(alignment);
        true
    }

    pub(crate) fn preview_intro(&mut self, prepared: &Self) {
        self.intro.clone_from(&prepared.intro);
    }

    pub(crate) fn failed(&self)->bool {self.failed}

    fn fill(&mut self, target: Option<u64>) -> Result<()> {
        let (format, codec, track_id, time_base, samples) = match &mut self.frames {
            Frames::Wide(audio) => {
                audio.fill()?;
                self.rate = audio.rate();
                self.channels = audio.channels();
                self.offset = 0;
                return Ok(());
            }
            Frames::Packets { format, codec, track_id, time_base, samples } =>
                (format, codec, *track_id, *time_base, samples),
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
            let skip = target.zip(time_base).map_or(0, |(ts, base)| {
                let delta = base.calc_time(ts.saturating_sub(packet.ts()));
                ((delta.seconds as f64 + delta.frac) * f64::from(spec.rate)).round() as usize
            });
            if skip >= pcm.frames() { continue; }
            if samples.as_ref().is_none_or(|buf| buf.capacity() < pcm.frames() * channels) {
                *samples = Some(SampleBuffer::new(pcm.capacity() as u64, spec));
            }
            samples.as_mut().unwrap().copy_interleaved_ref(pcm);
            self.rate = spec.rate;
            self.channels = channels as u16;
            self.offset = skip * channels;
            return Ok(());
        }
    }
}

impl Iterator for Decoder {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if let Some(intro) = &mut self.intro {
            if let Some(alignment) = intro.alignment.take() {
                let channels = usize::from(self.channels);
                intro.offset = alignment.align(self.rate, intro.offset / channels, intro.pcm.len() / channels) * channels;
            }
            if let Some(&sample) = intro.pcm.get(intro.offset) { intro.offset += 1; return Some(sample); }
            self.intro = None;
        }
        if self.offset == self.frames.samples().len() {
            if self.ended { return None; }
            if let Err(err)=self.fill(None) {
                self.failed = !matches!(err,Error::IoError(e) if e.kind()==std::io::ErrorKind::UnexpectedEof);
                self.ended=true;
                return None;
            }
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
        let position = self.duration.map_or(position, |d| position.min(d.saturating_sub(Duration::from_millis(1))));
        let map_err = |err| SeekError::Other(Box::new(err));
        let target = match &mut self.frames {
            Frames::Wide(audio) => {
                audio.seek(position).map_err(map_err)?;
                None
            }
            Frames::Packets { format, codec, track_id, time_base, .. } => {
                let target = time_base.map(|base| base.calc_timestamp(position.into()));
                let from = if target.is_some() { position.saturating_sub(Duration::from_millis(200)) } else { position };
                let to = SeekTo::Time { time: from.into(), track_id: Some(*track_id) };
                let seek = format.seek(SeekMode::Accurate, to).map_err(map_err)?;
                codec.reset();
                Some(target.unwrap_or(seek.required_ts))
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
    fn wide_flac_keeps_metadata_bounded() {
        let mut header = test_flac32().to_vec();
        header[4] = 0;
        header.truncate(42);
        header.extend_from_slice(&[0x84, 0xff, 0xff, 0xff]);
        assert!(Decoder::new(std::io::Cursor::new(header)).is_err());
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
