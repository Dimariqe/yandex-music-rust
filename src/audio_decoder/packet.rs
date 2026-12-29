use super::{aac, vorbis};
use symphonia::core::{
    audio::AudioBufferRef,
    codecs::{CodecParameters, Decoder, CODEC_TYPE_AAC, CODEC_TYPE_VORBIS},
    errors::Result,
    formats::Packet,
};

pub(super) enum PacketDecoder {
    Native(Box<dyn Decoder>),
    Vorbis(Box<vorbis::Surround>),
    Aac(Box<aac::Surround>),
}

impl PacketDecoder {
    pub(super) fn new(params: &CodecParameters, adts: Option<[u8; 7]>) -> Result<Self> {
        if params.codec == CODEC_TYPE_VORBIS && params.channels.is_some_and(|c| c.count() > 2) {
            return Ok(Self::Vorbis(Box::new(vorbis::Surround::new(params)?)));
        }
        match symphonia::default::get_codecs().make(params, &Default::default()) {
            Ok(codec) => Ok(Self::Native(codec)),
            Err(_) if params.codec == CODEC_TYPE_AAC => {
                Ok(Self::Aac(Box::new(aac::Surround::new(params, adts)?)))
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn reset(&mut self) {
        match self {
            Self::Native(codec) => codec.reset(),
            Self::Vorbis(codec) => codec.reset(),
            Self::Aac(codec) => codec.reset(),
        }
    }

    pub(super) fn decode(&mut self, packet: &Packet) -> Result<AudioBufferRef<'_>> {
        match self {
            Self::Native(codec) => codec.decode(packet),
            Self::Vorbis(codec) => codec.decode(packet.buf()),
            Self::Aac(codec) => codec.decode(packet.buf()),
        }
    }
}
