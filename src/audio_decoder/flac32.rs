mod samples;

use flac_codec::{
    metadata::{read_info, BlockList, Streaminfo},
    stream::{Frame, FrameHeader},
};
use std::io::{self, Read, Seek, SeekFrom};
use std::time::Duration;
use symphonia::core::{
    errors::{Error, Result},
    io::{MediaSource, MediaSourceStream, SeekBuffered},
};

pub(crate) struct WideFlac {
    stream: MediaSourceStream,
    metadata: BlockList,
    start: u64,
    next: u64,
    target: u64,
    planes: Vec<Vec<i64>>,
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

fn check_headers(stream: &mut MediaSourceStream) -> Result<u64> {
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
            return Ok(pos);
        }
    }
    Err(Error::LimitError("too many FLAC metadata blocks"))
}

impl WideFlac {
    pub(crate) fn new(mut stream: MediaSourceStream, with_tags: bool) -> Result<Self> {
        let start = check_headers(&mut stream)?;
        let metadata = if with_tags {
            BlockList::read(&mut stream).map_err(error)?
        } else {
            let info = read_info(&mut stream).map_err(error)?;
            if stream.seek_buffered(start) != start {
                stream.seek(SeekFrom::Start(start))?;
            }
            BlockList::new(info)
        };
        let info = metadata.streaminfo();
        if u32::from(info.bits_per_sample) != 32
            || info.sample_rate == 0
            || info.maximum_block_size < 16
            || info.minimum_block_size > info.maximum_block_size
        {
            return Err(Error::DecodeError("invalid FLAC format"));
        }
        let planes = vec![Vec::new(); usize::from(info.channels.get())];
        Ok(Self {
            stream,
            metadata,
            start,
            next: 0,
            target: 0,
            planes,
            samples: Vec::new(),
        })
    }

    pub(crate) fn metadata(&self) -> &BlockList {
        &self.metadata
    }

    pub(super) fn rate(&self) -> u32 {
        self.metadata.streaminfo().sample_rate
    }

    pub(super) fn channels(&self) -> u16 {
        u16::from(self.metadata.streaminfo().channels.get())
    }

    pub(crate) fn duration(&self) -> Option<Duration> {
        self.metadata
            .streaminfo()
            .total_samples
            .map(|n| Duration::from_secs_f64(n.get() as f64 / f64::from(self.rate())))
    }

    pub(super) fn seek(&mut self, time: Duration) -> Result<()> {
        self.target = (time.as_secs_f64() * f64::from(self.rate())).round() as u64;
        let info = self.metadata.streaminfo();
        if self.target < self.next || self.target - self.next >= u64::from(info.maximum_block_size)
        {
            let (offset, sample) = locate(&mut self.stream, info, self.start, self.target)?;
            self.stream.seek(SeekFrom::Start(offset))?;
            self.next = sample;
        }
        Ok(())
    }

    pub(crate) fn fill(&mut self) -> Result<()> {
        let info = self.metadata.streaminfo();
        loop {
            let remaining = info
                .total_samples
                .map(|n| n.get().saturating_sub(self.next));
            if remaining == Some(0) {
                return Err(Error::IoError(io::ErrorKind::UnexpectedEof.into()));
            }
            let frame = Frame::read(&mut self.stream, info).map_err(|e| match e {
                flac_codec::Error::Io(e)
                    if e.kind() == io::ErrorKind::UnexpectedEof && remaining.is_some() =>
                {
                    Error::DecodeError("truncated FLAC frame")
                }
                other => error(other),
            })?;
            let n = u64::from(u16::from(frame.header.block_size));
            if frame_start(&frame.header, info) != Some(self.next)
                || remaining.is_some_and(|r| r < n)
            {
                return Err(Error::DecodeError("inconsistent FLAC frame"));
            }
            let skip = self.target.saturating_sub(self.next);
            self.next += n;
            if skip < n {
                return samples::decode(frame, skip as usize, &mut self.planes, &mut self.samples);
            }
        }
    }
}

fn locate(
    stream: &mut MediaSourceStream,
    info: &Streaminfo,
    start: u64,
    target: u64,
) -> io::Result<(u64, u64)> {
    let mut lo = (start, 0);
    let Some((bytes, total)) = stream.byte_len().zip(info.total_samples) else {
        return Ok(lo);
    };
    if !stream.is_seekable() || bytes <= start || target == 0 || target >= total.get() {
        return Ok(lo);
    }
    let mut hi = (bytes, total.get());
    let window = info
        .maximum_frame_size
        .map_or(65536, |n| u64::from(n.get()) * 2 + 32)
        .clamp(4096, 512 * 1024);
    let mut data = vec![0; window.min(bytes - start) as usize];
    for _ in 0..20 {
        let span = hi.0 - lo.0;
        if span <= window || target == lo.1 {
            break;
        }
        let estimate = u128::from(span) * u128::from(target - lo.1) / u128::from(hi.1 - lo.1);
        let offset = (estimate as u64).saturating_sub(window / 2);
        if offset == 0 {
            break;
        }
        let pos = lo.0 + offset;
        let count = window.min(hi.0 - pos) as usize;
        stream.seek(SeekFrom::Start(pos))?;
        stream.read_exact(&mut data[..count])?;
        let mut found = false;
        for (i, pair) in data[..count].windows(2).enumerate() {
            if pair[0] != 0xff || pair[1] & 0xfe != 0xf8 {
                continue;
            }
            let Ok(header) = FrameHeader::read(&mut &data[i..count], info) else {
                continue;
            };
            let Some(sample) = frame_start(&header, info) else {
                continue;
            };
            let end = sample.saturating_add(u64::from(u16::from(header.block_size)));
            if sample <= lo.1 || end > hi.1 {
                continue;
            }
            let point = (pos + i as u64, sample);
            found = true;
            if sample > target {
                hi = point;
                break;
            }
            lo = point;
            if target < end {
                return Ok(lo);
            }
        }
        if !found {
            break;
        }
    }
    Ok(lo)
}

fn frame_start(header: &FrameHeader, info: &Streaminfo) -> Option<u64> {
    if u32::from(header.bits_per_sample) != 32
        || u32::from(header.sample_rate) != info.sample_rate
        || header.channel_assignment.count() != info.channels.get()
        || u16::from(header.block_size) > info.maximum_block_size
    {
        return None;
    }
    let step = if header.blocking_strategy {
        1
    } else {
        u64::from(info.maximum_block_size)
    };
    header.frame_number.0.checked_mul(step)
}
