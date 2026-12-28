use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

const RUNTIME: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/onnxruntime.dll"));
const SHA: &str = "0c42dc4e278f0968fdf9ebf1b1e54a74c657a9942e70803e453c91993451cf4c";

fn verified(file: &Path) -> io::Result<File> {
    if !file.symlink_metadata()?.is_file() {
        return Err(io::Error::other("Недопустимый путь ONNX Runtime"));
    }
    let mut handle = OpenOptions::new().read(true).share_mode(1).open(file)?;
    if handle.metadata()?.len() == RUNTIME.len() as u64 {
        let mut hash = Sha256::new();
        io::copy(&mut handle, &mut hash)?;
        if format!("{:x}", hash.finalize()) == SHA {
            return Ok(handle);
        }
    }
    Err(io::Error::other("Неверная контрольная сумма ONNX Runtime"))
}

fn install(file: &Path) -> io::Result<File> {
    if let Ok(handle) = verified(file) {
        return Ok(handle);
    }
    let mut tmp = tempfile::NamedTempFile::new_in(file.parent().unwrap())?;
    tmp.write_all(RUNTIME)?;
    tmp.as_file().sync_all()?;
    if let Err(err) = tmp.persist(file) {
        return verified(file).map_err(|_| err.error);
    }
    verified(file)
}

pub(super) fn environment() -> Result<ort::environment::Environment, String> {
    let dir = crate::config::cache_dir().join("studio");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir
        .canonicalize()
        .map_err(|e| e.to_string())?
        .join(format!("onnxruntime-{}.dll", &SHA[..16]));
    let _guard = install(&file).map_err(|e| e.to_string())?;
    ort::init_from(&file)
        .map_err(|e| e.to_string())?
        .build()
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_cpu_runtime_repairs_corrupt_cache_and_reuses_verified_copy() {
        assert_eq!(format!("{:x}", Sha256::digest(RUNTIME)), SHA);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.dll");
        fs::write(&file, b"broken").unwrap();
        assert!(verified(&file).is_err());
        let guard = install(&file).unwrap();
        assert!(OpenOptions::new().write(true).open(&file).is_err());
        let second = install(&file).unwrap();
        assert_eq!(second.metadata().unwrap().len(), RUNTIME.len() as u64);
        drop(guard);
    }
}
