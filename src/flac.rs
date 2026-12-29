//! FLAC из MP4, в котором Яндекс отдаёт lossless: кадры те же, меняется только обёртка.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};

type Res<T> = Result<T, String>;

/// Блок метаданных FLAC: тип и содержимое.
pub type Block = (u8, Vec<u8>);

fn be32(b: &[u8], at: usize) -> Res<u32> {
    b.get(at..at + 4).map(|x| u32::from_be_bytes([x[0], x[1], x[2], x[3]])).ok_or_else(|| "MP4 обрывается".into())
}

fn be64(b: &[u8], at: usize) -> Res<u64> {
    Ok(((be32(b, at)? as u64) << 32) | be32(b, at + 4)? as u64)
}

/// Вложенные боксы: тип и содержимое без заголовка.
fn children(mut b: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    std::iter::from_fn(move || {
        let header = b.get(..8)?;
        let (head, len) = match be32(header, 0).ok()? {
            0 => (8, b.len()),
            1 => (16, usize::try_from(be64(b, 8).ok()?).ok()?),
            n => (8, n as usize),
        };
        let body = b.get(head..len)?;
        b = &b[len..];
        Some((header[4..8].try_into().ok()?, body))
    })
}

fn child<'a>(b: &'a [u8], kind: &[u8; 4]) -> Res<&'a [u8]> {
    children(b).find(|(k, _)| k == kind).map(|(_, c)| c).ok_or_else(|| format!("в MP4 нет {}", String::from_utf8_lossy(kind)))
}

struct Container {
    moov: Vec<u8>,
    media: Vec<std::ops::Range<u64>>,
}

fn read_container(f: &mut File) -> Res<Container> {
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let mut at = 0u64;
    let mut media = Vec::new();
    let mut moov = None;
    while len - at >= 8 {
        f.seek(SeekFrom::Start(at)).map_err(|e| e.to_string())?;
        let mut h = [0u8; 16];
        f.read_exact(&mut h[..8]).map_err(|e| e.to_string())?;
        let (head, size) = match be32(&h, 0)? {
            0 => (8, len - at),
            1 => {
                f.read_exact(&mut h[8..]).map_err(|e| e.to_string())?;
                (16, be64(&h, 8)?)
            }
            s => (8, s as u64),
        };
        if size < head || size > len - at {
            return Err("Повреждён заголовок MP4".into());
        }
        match &h[4..8] {
            b"moov" => {
                if moov.is_some() || size - head > 32 << 20 {
                    return Err("Некорректный блок метаданных MP4".into());
                }
                let mut bytes = vec![0u8; (size - head) as usize];
                f.read_exact(&mut bytes).map_err(|e| e.to_string())?;
                moov = Some(bytes);
            }
            b"mdat" => media.push(at + head..at + size),
            _ => {}
        }
        at += size;
    }
    Ok(Container { moov: moov.ok_or("в MP4 нет moov")?, media })
}

struct Layout {
    /// Блоки метаданных из dfLa.
    blocks: Vec<Block>,
    /// Куски файла с кадрами по порядку: смещение и длина.
    parts: Vec<(u64, u64)>,
}

fn layout(container: &Container) -> Res<Layout> {
    let stbl = children(&container.moov)
        .filter(|(k, _)| k == b"trak")
        .find_map(|(_, t)| child(t, b"mdia").and_then(|m| child(m, b"minf")).and_then(|m| child(m, b"stbl")).ok().filter(|s| has_flac(s)))
        .ok_or("в MP4 нет дорожки FLAC")?;

    let stsd = child(stbl, b"stsd")?;
    let entry = child(stsd.get(8..).unwrap_or_default(), b"fLaC")?;
    let dfla = child(entry.get(28..).unwrap_or_default(), b"dfLa")?;
    let mut blocks = Vec::new();
    let mut b = dfla.get(4..).unwrap_or_default();
    while b.len() >= 4 {
        let len = ((b[1] as usize) << 16) | ((b[2] as usize) << 8) | b[3] as usize;
        let body = b.get(4..4 + len).ok_or("dfLa обрывается")?;
        let kind = b[0] & 0x7F;
        if (blocks.is_empty() && kind != 0) || (kind == 0 && (len != 34 || !blocks.is_empty())) {
            return Err("Повреждён заголовок FLAC".into());
        }
        if !matches!(kind, 1 | 4 | 6) {
            blocks.push((kind, body.to_vec()));
        }
        if b[0] & 0x80 != 0 {
            break;
        }
        b = &b[4 + len..];
    }
    if blocks.first().map(|(t, _)| *t) != Some(0) {
        return Err("в dfLa нет STREAMINFO".into());
    }

    let stsz = child(stbl, b"stsz")?;
    let (fixed, count) = (be32(stsz, 4)?, be32(stsz, 8)? as usize);
    if count == 0 || (fixed == 0 && count > stsz.len().saturating_sub(12) / 4) {
        return Err("Повреждена таблица размеров кадров MP4".into());
    }
    let (offsets, step) = match child(stbl, b"stco") {
        Ok(table) => (table, 4),
        Err(_) => (child(stbl, b"co64")?, 8),
    };
    let chunks = be32(offsets, 4)? as usize;
    let stsc = child(stbl, b"stsc")?;
    let runs = be32(stsc, 4)? as usize;
    if chunks > offsets.len().saturating_sub(8) / step
        || runs > stsc.len().saturating_sub(8) / 12
        || runs == 0 || runs > chunks || be32(stsc, 8)? != 1
    {
        return Err("Ошибка таблицы фрагментов MP4".into());
    }

    let mut parts: Vec<(u64, u64)> = Vec::new();
    let mut sample = 0;
    let mut media = container.media.iter().peekable();
    for run in 0..runs {
        let start = be32(stsc, 8 + run * 12)? as usize;
        let end = if run + 1 == runs { chunks + 1 } else { be32(stsc, 20 + run * 12)? as usize };
        let per = be32(stsc, 12 + run * 12)? as usize;
        if end <= start || end > chunks + 1 || per == 0 || per > (count - sample) / (end - start) {
            return Err("Число кадров в MP4 не совпадает с таблицей".into());
        }
        for chunk in start..end {
            let at = 8 + (chunk - 1) * step;
            let off = if step == 4 { u64::from(be32(offsets, at)?) } else { be64(offsets, at)? };
            let mut len = u64::from(fixed) * per as u64;
            if fixed == 0 {
                for i in sample..sample + per {
                    let bytes = be32(stsz, 12 + 4 * i)?;
                    if bytes == 0 { return Err("Пустой кадр MP4".into()); }
                    len += u64::from(bytes);
                }
            }
            sample += per;
            while media.peek().is_some_and(|range| range.end <= off) {
                media.next();
            }
            if !media.peek().is_some_and(|range| range.contains(&off) && len <= range.end - off) {
                return Err("Кадр находится за пределами аудиоданных MP4".into());
            }
            match parts.last_mut() {
                Some((o, l)) if *o + *l > off => return Err("Фрагменты MP4 пересекаются".into()),
                Some((o, l)) if *o + *l == off => *l += len,
                _ => parts.push((off, len)),
            }
        }
    }
    if sample != count {
        return Err(format!("в MP4 {count} кадров, а по таблицам нашлось {sample}"));
    }
    Ok(Layout { blocks, parts })
}

fn has_flac(stbl: &[u8]) -> bool {
    child(stbl, b"stsd").ok().and_then(|s| s.get(8..)).is_some_and(|e| child(e, b"fLaC").is_ok())
}

/// Переложить FLAC из MP4 `src` в файл `dst`; `extra` — свои блоки метаданных (теги, обложка).
pub fn from_mp4(
    src: &mut File,
    dst: &mut File,
    extra: Vec<Block>,
    cancelled: impl Fn() -> bool,
) -> Res<()> {
    let Layout { mut blocks, parts } = layout(&read_container(src)?)?;
    // Свои теги и обложка вместо тех, что были; отступ не нужен.
    blocks.extend(extra);
    let mut out = std::io::BufWriter::new(dst);
    out.write_all(b"fLaC").map_err(|e| e.to_string())?;
    for (i, (t, body)) in blocks.iter().enumerate() {
        let last = if i + 1 == blocks.len() { 0x80 } else { 0 };
        let len = body.len() as u32;
        if len >= 1 << 24 {
            return Err("блок метаданных FLAC больше 16 МБ".into());
        }
        let mut header = len.to_be_bytes();
        header[0] = last | t;
        out.write_all(&header).and_then(|_| out.write_all(body)).map_err(|e| e.to_string())?;
    }
    let mut buffer = vec![0; 128 << 10];
    for (off, len) in parts {
        src.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
        let mut left = len;
        while left > 0 {
            if cancelled() {
                return Err("Скачивание остановлено".into());
            }
            let n = left.min(buffer.len() as u64) as usize;
            src.read_exact(&mut buffer[..n]).map_err(|e| e.to_string())?;
            out.write_all(&buffer[..n]).map_err(|e| e.to_string())?;
            left -= n as u64;
        }
    }
    out.into_inner().map_err(|e| e.to_string())?.sync_all().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(body);
        b
    }

    fn table(vals: &[u32]) -> Vec<u8> {
        vals.iter().flat_map(|v| v.to_be_bytes()).collect()
    }

    /// MP4 с тремя кадрами в двух кусках и разрывом между ними.
    fn sample_mp4() -> Vec<u8> {
        let streaminfo = [7u8; 34];
        let mut dfla = vec![0, 0, 0, 0, 0x80, 0, 0, 34];
        dfla.extend_from_slice(&streaminfo);
        let mut entry = vec![0u8; 28];
        entry.extend(boxed(b"dfLa", &dfla));
        let mut stsd = table(&[0, 1]);
        stsd.extend(boxed(b"fLaC", &entry));
        let head_len = 8 + 16; // ftyp и заголовок mdat
        let frames: [&[u8]; 3] = [b"AAA", b"BB", b"C"];
        let mut stbl = boxed(b"stsd", &stsd);
        stbl.extend(boxed(b"stsz", &table(&[0, 0, 3, 3, 2, 1])));
        stbl.extend(boxed(b"stsc", &table(&[0, 2, 1, 2, 1, 2, 1, 1])));
        stbl.extend(boxed(b"stco", &table(&[0, 2, head_len, head_len + 5 + 3])));
        let moov = boxed(b"moov", &boxed(b"trak", &boxed(b"mdia", &boxed(b"minf", &boxed(b"stbl", &stbl)))));
        let mut mdat = Vec::new();
        mdat.extend_from_slice(frames[0]);
        mdat.extend_from_slice(frames[1]);
        mdat.extend_from_slice(b"xxx");
        mdat.extend_from_slice(frames[2]);
        let mut file = boxed(b"ftyp", b"");
        file.extend(boxed(b"mdat", &[vec![0u8; 8], mdat].concat()));
        file.extend(moov);
        file
    }

    fn convert(src: &[u8]) -> Res<Vec<u8>> {
        let mut input = tempfile::tempfile().unwrap();
        let mut output = tempfile::tempfile().unwrap();
        input.write_all(src).unwrap();
        from_mp4(&mut input, &mut output, vec![(4, b"tags".to_vec())], || false)?;
        output.rewind().unwrap();
        let mut data = Vec::new();
        output.read_to_end(&mut data).unwrap();
        Ok(data)
    }

    fn set_u32(mp4: &mut [u8], table: &[u8; 4], field: usize, value: u32) {
        let at = mp4.windows(4).position(|k| k == table).unwrap() + 4 + field * 4;
        mp4[at..at + 4].copy_from_slice(&value.to_be_bytes());
    }

    #[test]
    fn inconsistent_tables_and_offsets_never_silently_change_the_recording() {
        for (table, field, value) in [
            (b"stsc", 3, 3),
            (b"stsc", 5, 1),
            (b"stsc", 6, 2),
            (b"stco", 2, 0),
            (b"stco", 3, 26),
            (b"stco", 3, 48),
            (b"stsz", 4, 0),
            (b"stsz", 3, 32),
        ] {
            let mut mp4 = sample_mp4();
            set_u32(&mut mp4, table, field, value);
            assert!(convert(&mp4).is_err(), "{} field {field} = {value}", String::from_utf8_lossy(table));
        }
    }

    #[test]
    fn oversized_or_truncated_boxes_are_rejected_before_allocation() {
        for kind in [b"moov", b"mdat"] {
            for length in [0, 7, 15, 17, u64::MAX] {
                let mut file = 1u32.to_be_bytes().to_vec();
                file.extend(kind);
                file.extend(length.to_be_bytes());
                assert!(convert(&file).is_err());
            }
        }
        for len in (0..sample_mp4().len()).step_by(7) {
            assert!(convert(&sample_mp4()[..len]).is_err());
        }
    }

    #[test]
    fn cancellation_stops_copying_a_large_recording() {
        let mut input = tempfile::tempfile().unwrap();
        let mut output = tempfile::tempfile().unwrap();
        input.write_all(&sample_mp4()).unwrap();
        assert!(from_mp4(&mut input, &mut output, Vec::new(), || true).is_err());
    }

    #[test]
    fn remux() {
        let out = convert(&sample_mp4()).unwrap();
        let mut want = b"fLaC\x00\x00\x00\x22".to_vec();
        want.extend_from_slice(&[7u8; 34]);
        want.extend_from_slice(b"\x84\x00\x00\x04tags");
        want.extend_from_slice(b"AAABBC");
        assert_eq!(out, want);
    }
}
