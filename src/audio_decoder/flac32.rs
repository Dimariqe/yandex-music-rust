use flac_codec::decode::{FlacSampleReader, Metadata};
use flac_codec::metadata::BlockList;
use std::io::{self, Read, Seek, SeekFrom};
use std::time::Duration;
use symphonia::core::{
    errors::{Error, Result},
    io::{MediaSourceStream, SeekBuffered},
};

pub(crate) struct WideFlac {
    reader: FlacSampleReader<MediaSourceStream>,
    pub(super) samples: Vec<f32>,
}

fn error(e: flac_codec::Error) -> Error {
    match e {
        flac_codec::Error::Io(e) => Error::IoError(e),
        _ => Error::DecodeError("invalid FLAC frame"),
    }
}

pub(crate) fn detected(source: &mut MediaSourceStream) -> io::Result<bool> {
    let mut sig = [0; 22];
    source.read_exact(&mut sig[..4])?;
    let flac = &sig[..4] == b"fLaC";
    if flac {
        source.read_exact(&mut sig[4..])?;
    }
    source.seek_buffered(0);
    Ok(flac && sig[4] & 127 == 0 && sig[20] & 1 == 1 && sig[21] >> 4 == 15)
}

fn check_headers(stream: &mut MediaSourceStream) -> Result<()> {
    let mut pos = 4;
    for _ in 0..1024 {
        if stream.seek_buffered(pos) != pos {
            stream.seek(SeekFrom::Start(pos))?;
        }
        let mut header = [0; 4];
        stream.read_exact(&mut header)?;
        let size = u32::from_be_bytes(header) & 0x00ff_ffff;
        pos += 4 + u64::from(size);
        if pos > 12 << 20 {
            return Err(Error::LimitError("FLAC metadata too large"));
        }
        if header[0] & 128 != 0 {
            if stream.seek_buffered(0) != 0 {
                stream.rewind()?;
            }
            return Ok(());
        }
    }
    Err(Error::LimitError("too many FLAC metadata blocks"))
}

impl WideFlac {
    pub(crate) fn new(mut stream: MediaSourceStream) -> Result<Self> {
        check_headers(&mut stream)?;
        let reader = FlacSampleReader::new_seekable(stream).map_err(error)?;
        if reader.bits_per_sample() != 32
            || reader.sample_rate() == 0
            || reader.channel_count() == 0
        {
            return Err(Error::DecodeError("invalid FLAC format"));
        }
        Ok(Self {
            reader,
            samples: Vec::new(),
        })
    }

    pub(crate) fn metadata(&self) -> &BlockList {
        self.reader.metadata()
    }

    pub(super) fn rate(&self) -> u32 {
        self.reader.sample_rate()
    }

    pub(super) fn channels(&self) -> u16 {
        u16::from(self.reader.channel_count())
    }

    pub(crate) fn duration(&self) -> Option<Duration> {
        self.reader
            .total_samples()
            .map(|n| Duration::from_secs_f64(n as f64 / f64::from(self.rate())))
    }

    pub(super) fn seek(&mut self, time: Duration) -> Result<()> {
        let target = (time.as_secs_f64() * f64::from(self.rate())).round() as u64;
        self.reader.seek(target).map_err(error)
    }

    pub(crate) fn fill(&mut self) -> Result<()> {
        let buf = self.reader.fill_buf().map_err(error)?;
        let count = buf.len();
        if count == 0 {
            return Err(Error::IoError(io::ErrorKind::UnexpectedEof.into()));
        }
        self.samples.clear();
        self.samples
            .extend(buf.iter().map(|&s| s as f32 * (1.0 / 2147483648.0)));
        self.reader.consume(count);
        Ok(())
    }
}
