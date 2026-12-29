use flac_codec::{
    metadata::BlockList,
    stream::{Frame, FrameHeader},
};
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use symphonia::core::{
    checksum::Crc32,
    formats::FormatReader,
    io::{MediaSourceStream, Monitor},
};
use symphonia::default::formats::MpaReader;

fn length(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[..4].try_into().unwrap())
}

fn payload(file: &mut File, size: u64) -> Option<([u8; 64], u64)> {
    let mut start = 0;
    for _ in 0..8 {
        let mut header = [0; 64];
        let available = size.checked_sub(start)?;
        if available < 8 {
            return None;
        }
        let count = available.min(header.len() as u64) as usize;
        file.read_exact(&mut header[..count]).ok()?;
        let skip = crate::tags::existing_id3_len(&header);
        if skip == 0 {
            return Some((header, available));
        }
        start += skip as u64;
        file.seek(SeekFrom::Start(start)).ok()?;
    }
    None
}

fn read_tail(file: &mut File, available: u64, limit: u64) -> Option<Vec<u8>> {
    let count = available.min(160) as usize;
    let mut trailer = [0; 160];
    let end = &mut trailer[..count];
    file.seek(SeekFrom::End(-(count as i64))).ok()?;
    file.read_exact(end).ok()?;
    let mut skip = 0u64;
    let mut end = &end[..];
    if end.len() >= 128 && end[end.len() - 128..].starts_with(b"TAG") {
        end = &end[..end.len() - 128];
        skip = 128;
    }
    if end.len() >= 32 && end[end.len() - 32..].starts_with(b"APETAGEX") {
        let footer = &end[end.len() - 32..];
        let size = u32::from_le_bytes(footer[12..16].try_into().unwrap());
        if size >= 32 {
            skip += u64::from(size);
            if footer[23] & 0x80 != 0 {
                skip += 32;
            }
        }
    }
    let n = available.checked_sub(skip)?.min(limit);
    file.seek(SeekFrom::End(-((skip + n) as i64))).ok()?;
    let mut data = vec![0; n as usize];
    file.read_exact(&mut data).ok()?;
    Some(data)
}

fn mp3_bytes(header: &[u8; 64]) -> Option<u64> {
    let mono = header[3] >> 6 == 3;
    let offset = 4 + match (header[1] & 0x18 == 0x18, mono) {
        (true, false) => 32,
        (false, true) => 9,
        _ => 17,
    };
    let tag = &header[offset..];
    if !matches!(&tag[..4], b"Xing" | b"Info") {
        return None;
    }
    let flags = length(&tag[4..]);
    if flags & 2 == 0 {
        return None;
    }
    Some(u64::from(length(&tag[8 + 4 * (flags & 1) as usize..])))
}

fn mp3_complete(tail: Vec<u8>) -> bool {
    let bytes = std::sync::Arc::<[u8]>::from(tail);
    let stream = MediaSourceStream::new(Box::new(Cursor::new(bytes.clone())), Default::default());
    let Ok(mut reader) = MpaReader::try_new(stream, &Default::default()) else {
        return false;
    };
    let mut last = None;
    while let Ok(packet) = reader.next_packet() {
        last = Some(packet);
    }
    last.is_some_and(|p| bytes.ends_with(p.buf()))
}

fn adts_complete(bytes: &[u8]) -> bool {
    bytes.windows(7).enumerate().rev().any(|(i, h)| {
        if h[0] != 0xff || h[1] & 0xf6 != 0xf0 {
            return false;
        }
        let size =
            (usize::from(h[3] & 3) << 11) | (usize::from(h[4]) << 3) | usize::from(h[5] >> 5);
        size > 7 && i + size == bytes.len()
    })
}

fn ogg_complete(bytes: &[u8]) -> bool {
    bytes.windows(27).enumerate().rev().any(|(i, h)| {
        if !h.starts_with(b"OggS\0") || h[5] & 4 == 0 {
            return false;
        }
        let page = &bytes[i..];
        let segments = usize::from(h[26]);
        let Some(lacing) = page.get(27..27 + segments) else {
            return false;
        };
        if 27 + segments + lacing.iter().map(|&n| usize::from(n)).sum::<usize>() != page.len() {
            return false;
        }
        let mut crc = Crc32::new(0);
        crc.process_buf_bytes(&page[..22]);
        crc.process_buf_bytes(&[0; 4]);
        crc.process_buf_bytes(&page[26..]);
        crc.crc().to_le_bytes() == page[22..26]
    })
}

fn flac_complete(header: &mut [u8; 64], bytes: &[u8]) -> bool {
    if length(&header[4..]) & 0x7fff_ffff != 34 {
        return false;
    }
    header[4] |= 0x80;
    let Ok(blocks) = BlockList::read(&header[..42]) else {
        return false;
    };
    let info = blocks.streaminfo();
    bytes.windows(2).enumerate().rev().any(|(i, h)| {
        if h[0] != 0xff || h[1] & 0xfe != 0xf8 {
            return false;
        }
        let chunk = &bytes[i..];
        let Ok(frame) = FrameHeader::read(&mut &chunk[..], info) else {
            return false;
        };
        if let Some(total) = info.total_samples {
            let step = if frame.blocking_strategy {
                1
            } else {
                u64::from(info.maximum_block_size)
            };
            let samples = u64::from(u16::from(frame.block_size));
            if frame
                .frame_number
                .0
                .checked_mul(step)
                .and_then(|n| n.checked_add(samples))
                != Some(total.get())
            {
                return false;
            }
        }
        let mut rest = chunk;
        Frame::read(&mut rest, info).is_ok() && rest.is_empty()
    })
}

pub(super) fn verified(path: &Path) -> Option<&'static str> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let (mut head, available) = payload(&mut file, meta.len())?;
    let ext = super::audio_ext(&head)?;
    let complete = match ext {
        "wav" => {
            let size = u32::from_le_bytes(head[4..8].try_into().unwrap());
            size == u32::MAX || u64::from(size) + 8 <= available
        }
        "flac" => {
            let size = u64::from(length(&head[14..]) & 0xff_ffff);
            let limit = if size == 0 { 2 << 20 } else { size };
            flac_complete(&mut head, &read_tail(&mut file, available, limit)?)
        }
        "mp3" => {
            mp3_bytes(&head).is_none_or(|n| n <= available)
                && mp3_complete(read_tail(&mut file, available, 32 << 10)?)
        }
        "aac" => adts_complete(&read_tail(&mut file, available, 16 << 10)?),
        "ogg" => ogg_complete(&read_tail(&mut file, available, 66 << 10)?),
        _ => true,
    };
    if !complete {
        return None;
    }
    file.rewind().ok()?;
    super::Decoder::new(file).ok()?;
    Some(ext)
}
