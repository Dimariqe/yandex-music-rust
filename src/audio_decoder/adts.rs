use std::io::{self, Read, Seek, SeekFrom};
use std::sync::OnceLock;
use symphonia::core::{
    formats::{FormatOptions, FormatReader},
    io::{MediaSource, MediaSourceStream, ReadBytes},
    probe::{Instantiate, Probe, QueryDescriptor},
};
use symphonia::default::formats::AdtsReader;

pub(crate) fn packet_len(h: &[u8]) -> Option<usize> {
    if h.len() < 7 || h[0] != 0xff || h[1] & 0xf6 != 0xf0 || h[6] & 3 != 0 {
        return None;
    }
    let bytes = (usize::from(h[3] & 3) << 11) | (usize::from(h[4]) << 3) | usize::from(h[5] >> 5);
    (bytes > 7).then_some(bytes)
}

pub(crate) enum Block {
    Tag(usize),
    Audio([u8; 7], usize),
}

pub(crate) fn read_header(stream: &mut impl Read) -> io::Result<Option<Block>> {
    let mut h = [0; 7];
    stream.read_exact(&mut h)?;
    if &h[..3] == b"ID3" {
        let mut tag = [0; 10];
        tag[..7].copy_from_slice(&h);
        stream.read_exact(&mut tag[7..])?;
        return Ok(Some(Block::Tag(crate::tags::existing_id3_len(&tag))));
    }
    if &h[..3] == b"TAG" || &h == b"APETAGE" {
        return Ok(None);
    }
    let size = packet_len(&h).ok_or(io::ErrorKind::InvalidData)?;
    Ok(Some(Block::Audio(h, size)))
}

#[derive(Default)]
struct Packet {
    data: Vec<u8>,
    offset: usize,
}

impl Packet {
    fn read(&mut self, stream: &mut MediaSourceStream, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.offset == self.data.len() {
            let (mut h, n) = loop {
                match read_header(stream)? {
                    Some(Block::Tag(n)) => stream.ignore_bytes((n - 10) as u64)?,
                    Some(Block::Audio(header, size)) => break (header, size),
                    None => return Ok(0),
                }
            };
            if h[1] & 1 == 0 {
                return Err(io::ErrorKind::Unsupported.into());
            }
            h[1] = 0xf1;
            self.data.resize(n, 0);
            self.offset = n;
            self.data[..7].copy_from_slice(&h);
            stream.read_exact(&mut self.data[7..])?;
            self.offset = 0;
        }
        let count = buf.len().min(self.data.len() - self.offset);
        buf[..count].copy_from_slice(&self.data[self.offset..self.offset + count]);
        self.offset += count;
        Ok(count)
    }
}

struct Payload {
    source: MediaSourceStream,
    start: u64,
    packet: Option<Packet>,
}

impl Read for Payload {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.packet {
            Some(packet) => packet.read(&mut self.source, buf),
            None => self.source.read(buf),
        }
    }
}

impl Seek for Payload {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let start = self.start;
        let offset = match from {
            SeekFrom::Start(n) => start.checked_add(n),
            SeekFrom::Current(n) => {
                let buffered = self.packet.as_ref().map_or(0, |p| p.data.len() - p.offset);
                self.source
                    .pos()
                    .checked_sub(buffered as u64)
                    .and_then(|pos| pos.checked_add_signed(n))
            }
            SeekFrom::End(n) => self
                .source
                .byte_len()
                .and_then(|len| len.checked_add_signed(n)),
        };
        let pos = offset
            .filter(|&p| p >= start)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let n = self.source.seek(SeekFrom::Start(pos))?;
        if let Some(packet) = &mut self.packet {
            packet.offset = packet.data.len();
        }
        n.checked_sub(start)
            .ok_or_else(|| io::ErrorKind::InvalidData.into())
    }
}

impl MediaSource for Payload {
    fn is_seekable(&self) -> bool {
        self.source.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

fn open(
    mut source: MediaSourceStream,
    options: &FormatOptions,
) -> symphonia::core::errors::Result<Box<dyn FormatReader>> {
    let start = source.pos();
    use symphonia::core::io::SeekBuffered;
    let marker = source.read_be_u16()?;
    source.seek_buffered_rev(2);
    let packet = (marker == 0xfff9).then(Packet::default);
    let stream = MediaSourceStream::new(
        Box::new(Payload {
            source,
            start,
            packet,
        }),
        Default::default(),
    );
    Ok(Box::new(AdtsReader::try_new(stream, options)?))
}

pub(crate) fn probe() -> &'static Probe {
    static PROBE: OnceLock<Probe> = OnceLock::new();
    PROBE.get_or_init(|| {
        let mut probe = Probe::default();
        for mut desc in AdtsReader::query().iter().copied() {
            desc.markers = &[&[0xff, 0xf1], &[0xff, 0xf9]];
            desc.inst = Instantiate::Format(open);
            probe.register(&desc);
        }
        symphonia::default::register_enabled_formats(&mut probe);
        probe
    })
}
