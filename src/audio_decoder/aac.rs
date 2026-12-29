use kodecs_aac::{Channel, Decoder};
use symphonia::core::{
    audio::{AsAudioBufferRef, AudioBuffer, AudioBufferRef, Channels, Signal, SignalSpec},
    codecs::CodecParameters,
    errors::{Error, Result},
};

fn mapping(layout: &[Channel]) -> Result<(Channels, &'static [usize])> {
    use kodecs_aac::{
        Channel::{Pair as P, Single as S},
        Position::{Back, Front, Lfe, Side},
    };
    let front = Channels::FRONT_LEFT | Channels::FRONT_RIGHT | Channels::FRONT_CENTRE;
    let rear = Channels::REAR_LEFT | Channels::REAR_RIGHT;
    let side = Channels::SIDE_LEFT | Channels::SIDE_RIGHT;
    let sub = Channels::LFE1;
    let centre = Channels::REAR_CENTRE;
    match layout {
        [S(Front), P(Front), P(Front)] => Ok((front, &[1, 2, 0])),
        [S(Front), P(Front), P(Front), S(Back)] => Ok((front | centre, &[1, 2, 0, 3])),
        [S(Front), P(Front), P(Front), P(Back), P(Back)] => Ok((front | rear, &[1, 2, 0, 3, 4])),
        [S(Front), P(Front), P(Front), P(Side), P(Side)] => Ok((front | side, &[1, 2, 0, 3, 4])),
        [S(Front), P(Front), P(Front), P(Back), P(Back), S(Lfe)] => {
            Ok((front | sub | rear, &[1, 2, 0, 5, 3, 4]))
        }
        [S(Front), P(Front), P(Front), P(Side), P(Side), S(Lfe)] => {
            Ok((front | sub | side, &[1, 2, 0, 5, 3, 4]))
        }
        [S(Front), P(Front), P(Front), P(Back), P(Back), S(Back), S(Lfe)] => {
            Ok((front | sub | rear | centre, &[1, 2, 0, 6, 3, 4, 5]))
        }
        [S(Front), P(Front), P(Front), P(Side), P(Side), S(Back), S(Lfe)] => {
            Ok((front | sub | side | centre, &[1, 2, 0, 6, 5, 3, 4]))
        }
        [S(Front), P(Front), P(Front), P(Side), P(Side), P(Back), P(Back), S(Lfe)] => {
            Ok((front | sub | rear | side, &[1, 2, 0, 7, 5, 6, 3, 4]))
        }
        [S(Front), P(Front), P(Front), P(Front), P(Front), P(Back), P(Back), S(Lfe)] => Ok((
            front | sub | rear | Channels::FRONT_LEFT_CENTRE | Channels::FRONT_RIGHT_CENTRE,
            &[3, 4, 0, 7, 5, 6, 1, 2],
        )),
        _ => Err(Error::Unsupported("unsupported AAC channel layout")),
    }
}

struct Session {
    codec: Decoder,
    order: &'static [usize],
    samples: AudioBuffer<f32>,
}

impl Session {
    fn open(context: &[u8], adts: bool) -> Result<Self> {
        let codec = if adts {
            Decoder::from_adts(context)
        } else {
            Decoder::new(context)
        }
        .map_err(|_| Error::Unsupported("unsupported AAC audio configuration"))?;
        let config = codec.config();
        let (channels, order) = mapping(config.layout.channels())?;
        if usize::from(config.channels) != order.len()
            || config.rate == 0
            || config.core_rate != config.rate
            || codec.frame_len() != 1024
        {
            return Err(Error::Unsupported(
                "unsupported AAC frame size or channel count",
            ));
        }
        Ok(Self {
            codec,
            order,
            samples: AudioBuffer::new(1024, SignalSpec::new(config.rate, channels)),
        })
    }

    fn decode(&mut self, data: &[u8]) -> Result<AudioBufferRef<'_>> {
        self.samples.clear();
        self.samples.render_reserved(Some(1024));
        let n = {
            let mut output = self.samples.planes_mut();
            let mut planes: [&mut [f32]; 8] = Default::default();
            for (dest, &idx) in output.planes().iter_mut().zip(self.order) {
                planes[idx] = dest;
            }
            self.codec
                .decode_planar(data, &mut planes[..self.order.len()])
                .map_err(|_| Error::DecodeError("invalid multichannel AAC packet"))?
        };
        if n != 1024 {
            return Err(Error::DecodeError("invalid AAC frame size"));
        }
        Ok(self.samples.as_audio_buffer_ref())
    }
}

pub(super) struct Surround {
    header: Option<[u8; 7]>,
    context: Vec<u8>,
    packet: Vec<u8>,
    session: Option<Session>,
}

impl Surround {
    pub(super) fn new(params: &CodecParameters, adts: Option<[u8; 7]>) -> Result<Self> {
        let (header, context, session) =
            if let Some(extra) = params.extra_data.as_deref().filter(|v| v.len() <= 65536) {
                (None, extra.to_vec(), Some(Session::open(extra, false)?))
            } else if let Some(h) = adts {
                (Some(h), Vec::new(), None)
            } else {
                return Err(Error::Unsupported("missing AAC audio configuration"));
            };
        Ok(Self {
            header,
            context,
            packet: Vec::new(),
            session,
        })
    }

    pub(super) fn reset(&mut self) {
        self.session = None;
    }

    pub(super) fn decode(&mut self, data: &[u8]) -> Result<AudioBufferRef<'_>> {
        let input = if let Some(mut h) = self.header {
            let n = data.len() + h.len();
            if n > 8191 {
                return Err(Error::DecodeError("invalid ADTS frame length"));
            }
            h[3] = (h[3] & 0xfc) | ((n >> 11) as u8);
            h[4] = (n >> 3) as u8;
            h[5] = (h[5] & 31) | ((n as u8) << 5);
            self.packet.clear();
            self.packet.extend(h);
            self.packet.extend(data);
            if self.context.is_empty() {
                self.context.extend_from_slice(&self.packet);
            }
            self.packet.as_slice()
        } else {
            data
        };
        let session = match &mut self.session {
            Some(session) => session,
            slot @ None => slot.insert(Session::open(&self.context, self.header.is_some())?),
        };
        session.decode(input)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_decoder::{packet::PacketDecoder, Decoder as TrackDecoder};
    use rodio::Source;
    use std::{io::Cursor, time::Duration};
    use symphonia::core::codecs::CODEC_TYPE_AAC;

    #[test]
    fn six_channel_adts_preserves_duration_and_decodes_again_after_seeking() {
        let silence=b"\xff\xf1\x4d\x80\x03\x5f\xfc\x00\x00\x20\x01\x08\x80\x00\x00\x00\x23\x10\x00\x00\x00\x0c\x00\x00\x00\xe0";
        let mut audio = TrackDecoder::new(Cursor::new(silence.repeat(64))).unwrap();
        assert_eq!((audio.channels(), audio.sample_rate()), (6, 48000));
        assert_eq!(
            audio.by_ref().inspect(|x| assert_eq!(*x, 0.0)).count(),
            64 * 1024 * 6
        );
        for at in [679, 0, 1241, 137, 980] {
            audio.try_seek(Duration::from_millis(at)).unwrap();
            assert_eq!(audio.by_ref().count(), (64 * 1024 - at as usize * 48) * 6);
        }
    }

    #[test]
    fn only_uses_the_second_decoder_when_native_aac_cannot_open_the_layout() {
        for (index, n, surround) in [
            (1, 1, false),
            (2, 2, false),
            (3, 3, true),
            (4, 4, true),
            (5, 5, true),
            (6, 6, true),
            (12, 8, true),
        ] {
            let mut params = CodecParameters::new();
            params
                .for_codec(CODEC_TYPE_AAC)
                .with_extra_data(Box::new([0x11, 0x80 | (index << 3)]));
            let codec = PacketDecoder::new(&params, None).unwrap();
            assert_eq!(matches!(codec, PacketDecoder::Aac(_)), surround);
            if let PacketDecoder::Aac(audio) = codec {
                let session = audio.session.unwrap();
                assert_eq!(session.samples.spec().channels.count(), n);
                let mut channels = session.order.to_owned();
                channels.sort_unstable();
                assert!(channels.into_iter().eq(0..n));
            }
        }
    }

    #[test]
    fn refuses_incomplete_configs_and_oversized_raw_frames() {
        let mut params = CodecParameters::new();
        params.for_codec(CODEC_TYPE_AAC);
        assert!(Surround::new(&params, None).is_err());
        let mut decoder = Surround::new(&params, Some([255, 241, 77, 128, 3, 95, 252])).unwrap();
        assert!(decoder.decode(&[0; 8192]).is_err());
        params.with_extra_data(Box::new([0x11]));
        assert!(Surround::new(&params, None).is_err());
    }
}
