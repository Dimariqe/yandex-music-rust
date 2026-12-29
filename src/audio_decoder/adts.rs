use std::io::{self, Read, Seek, SeekFrom};
use std::sync::OnceLock;
use symphonia::core::{
    formats::{FormatOptions, FormatReader},
    io::{MediaSource, MediaSourceStream, ReadBytes},
    probe::{Instantiate, Probe, QueryDescriptor},
};
use symphonia::default::formats::AdtsReader;

struct Payload {
    source: MediaSourceStream,
    start: u64,
}

impl Read for Payload {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.source.read(buf)
    }
}

impl Seek for Payload {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let start = self.start;
        let offset = match from {
            SeekFrom::Start(n) => start.checked_add(n),
            SeekFrom::Current(n) => self.source.pos().checked_add_signed(n),
            SeekFrom::End(n) => self.source.byte_len().and_then(|len| len.checked_add_signed(n)),
        };
        let pos = offset
            .filter(|&p| p >= start)
            .ok_or(io::ErrorKind::InvalidInput)?;
        self.source.seek(SeekFrom::Start(pos)).map(|n| n - start)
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
    source: MediaSourceStream,
    options: &FormatOptions,
) -> symphonia::core::errors::Result<Box<dyn FormatReader>> {
    let start = source.pos();
    let stream = MediaSourceStream::new(Box::new(Payload { source, start }), Default::default());
    Ok(Box::new(AdtsReader::try_new(stream, options)?))
}

pub(crate) fn probe() -> &'static Probe {
    static PROBE: OnceLock<Probe> = OnceLock::new();
    PROBE.get_or_init(|| {
        let mut probe = Probe::default();
        for mut desc in AdtsReader::query().iter().copied() {
            desc.inst = Instantiate::Format(open);
            probe.register(&desc);
        }
        symphonia::default::register_enabled_formats(&mut probe);
        probe
    })
}
