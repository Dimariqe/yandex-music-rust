use lewton::{
    audio::{read_audio_packet_generic, PreviousWindowRight},
    header::{read_header_ident, read_header_setup, IdentHeader, SetupHeader},
};
use symphonia::core::{
    audio::{AsAudioBufferRef, AudioBuffer, AudioBufferRef, Signal, SignalSpec},
    codecs::{CodecParameters, Decoder, CODEC_TYPE_VORBIS},
    errors::{Error, Result},
    formats::Packet,
};

pub(super) enum PacketDecoder {
    Native(Box<dyn Decoder>),
    Multichannel(Box<Surround>),
}

impl PacketDecoder {
    pub(super) fn new(params: &CodecParameters) -> Result<Self> {
        if params.codec == CODEC_TYPE_VORBIS && params.channels.is_some_and(|c| c.count() > 2) {
            return Ok(Self::Multichannel(Box::new(Surround::new(params)?)));
        }
        symphonia::default::get_codecs()
            .make(params, &Default::default())
            .map(Self::Native)
    }

    pub(super) fn reset(&mut self) {
        match self {
            Self::Native(codec) => codec.reset(),
            Self::Multichannel(codec) => codec.prev = PreviousWindowRight::new(),
        }
    }

    pub(super) fn decode(&mut self, packet: &Packet) -> Result<AudioBufferRef<'_>> {
        match self {
            Self::Native(codec) => codec.decode(packet),
            Self::Multichannel(codec) => codec.decode(packet.buf()),
        }
    }
}

fn order(channels: usize) -> Result<&'static [usize]> {
    match channels {
        3 => Ok(&[0, 2, 1]),
        4 => Ok(&[0, 1, 2, 3]),
        5 => Ok(&[0, 2, 1, 3, 4]),
        6 => Ok(&[0, 2, 1, 5, 3, 4]),
        7 => Ok(&[0, 2, 1, 6, 5, 3, 4]),
        8 => Ok(&[0, 2, 1, 7, 5, 6, 3, 4]),
        _ => Err(Error::Unsupported("unsupported Vorbis channel layout")),
    }
}

pub(super) struct Surround {
    ident: IdentHeader,
    setup: SetupHeader,
    prev: PreviousWindowRight,
    order: &'static [usize],
    samples: AudioBuffer<f32>,
}

impl Surround {
    fn new(params: &CodecParameters) -> Result<Self> {
        let invalid = || Error::DecodeError("invalid multichannel Vorbis header");
        let extra = params.extra_data.as_deref().ok_or_else(invalid)?;
        let (header, setup) = extra.split_at_checked(30).ok_or_else(invalid)?;
        let ident = read_header_ident(header).map_err(|_| invalid())?;
        let channels = params.channels.ok_or_else(invalid)?;
        let order = order(channels.count())?;
        if usize::from(ident.audio_channels) != order.len() || ident.audio_sample_rate == 0 {
            return Err(invalid());
        }
        let blocks = (ident.blocksize_0, ident.blocksize_1);
        let setup =
            read_header_setup(setup, ident.audio_channels, blocks).map_err(|_| invalid())?;
        let spec = SignalSpec::new(ident.audio_sample_rate, channels);
        let samples = AudioBuffer::new(1 << ident.blocksize_1, spec);
        Ok(Self {
            ident,
            setup,
            prev: PreviousWindowRight::new(),
            order,
            samples,
        })
    }

    fn decode(&mut self, data: &[u8]) -> Result<AudioBufferRef<'_>> {
        self.samples.clear();
        let pcm = read_audio_packet_generic::<Vec<Vec<f32>>>(
            &self.ident,
            &self.setup,
            data,
            &mut self.prev,
        )
        .map_err(|_| Error::DecodeError("invalid Vorbis packet"))?;
        let len = pcm.first().map_or(0, Vec::len);
        if pcm.len() != self.order.len()
            || len > self.samples.capacity()
            || pcm.iter().any(|c| c.len() != len)
        {
            return Err(Error::DecodeError("invalid Vorbis channel lengths"));
        }
        self.samples.render_reserved(Some(len));
        for (to, &from) in self.order.iter().enumerate() {
            self.samples.chan_mut(to).copy_from_slice(&pcm[from]);
        }
        Ok(self.samples.as_audio_buffer_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use symphonia::core::audio::Channels;

    #[test]
    fn centre_lfe_and_surround_are_routed_to_wave_speaker_order() {
        for (src, want) in [
            ("LCR", "LRC"),
            ("LRab", "LRab"),
            ("LCRab", "LRCab"),
            ("LCRabF", "LRCFab"),
            ("LCRxyBF", "LRCFBxy"),
            ("LCRxyabF", "LRCFabxy"),
        ] {
            let got: String = order(src.len())
                .unwrap()
                .iter()
                .map(|&i| src.as_bytes()[i] as char)
                .collect();
            assert_eq!(got, want);
        }
        assert!(order(9).is_err());
    }

    #[test]
    fn multichannel_setup_requires_a_complete_matching_identification_header() {
        let mut params = CodecParameters::new();
        params
            .for_codec(CODEC_TYPE_VORBIS)
            .with_channels(Channels::FRONT_LEFT | Channels::FRONT_RIGHT | Channels::FRONT_CENTRE);
        for size in [0, 5, 29, 30, 31, 86] {
            params.with_extra_data(vec![0; size].into_boxed_slice());
            assert!(matches!(
                PacketDecoder::new(&params),
                Err(Error::DecodeError(_))
            ));
        }
    }
}
