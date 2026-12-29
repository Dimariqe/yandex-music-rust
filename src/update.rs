//! Обновления через релизы GitHub, как у оригинала: проверка раз в полчаса, тост
//! «Доступна версия …» с кнопкой «Обновить». Приложение — один exe, поэтому кнопка
//! скачивает `yamusic-rs.exe` нового релиза, сверяет SHA-256 с тем, что показывает GitHub,
//! и подменяет собой запущенный файл: Windows не даёт перезаписать работающий exe, но даёт
//! его переименовать. Старый файл (`*.old.exe`) удаляется при следующем запуске.
//! Если папка недоступна для записи, кнопка открывает страницу релиза. На Linux — всегда её.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Как часто спрашивать GitHub. У оригинала UPDATE_POLL_INTERVAL_MS — те же 30 минут.
pub const POLL: Duration = Duration::from_secs(30 * 60);

/// Имя exe в релизе.
const ASSET: &str = concat!(env!("CARGO_PKG_NAME"), ".exe");

pub const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
pub const AVAILABLE: bool =
    !REPOSITORY.is_empty() && option_env!("MUSIC_RUST_PUBLIC_UPDATES").is_some();

pub fn releases_url() -> String {
    format!("{REPOSITORY}/releases")
}

/// Аргумент, с которым обновлённый exe ждёт, пока закроется старый.
pub const AFTER_UPDATE: &str = "--after-update";

#[derive(Clone, Debug)]
pub struct Release {
    pub version: String,
    /// Страница релиза на GitHub.
    pub page: String,
    /// Exe: адрес, размер и SHA-256. Нет — обновить можно только руками.
    pub exe: Option<(String, u64, String)>,
}

fn client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        // GitHub API без User-Agent отвечает 403.
        .user_agent(concat!(
            env!("CARGO_PKG_NAME"),
            "/",
            env!("CARGO_PKG_VERSION")
        ))
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())
}

/// «v1.2.3» / «1.2.3» → (1, 2, 3). Пре-релизы (`/releases/latest` их и так не отдаёт) не нужны.
fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.strip_prefix('v').unwrap_or(s).split('.');
    let number = |value: &str| {
        if value.bytes().all(|c| c.is_ascii_digit()) {
            value.parse::<u32>().ok()
        } else {
            None
        }
    };
    let major = number(parts.next()?)?;
    let minor = number(parts.next()?)?;
    let patch = number(parts.next().unwrap_or("0"))?;
    parts.next().is_none().then_some((major, minor, patch))
}

/// Последний релиз, если он новее запущенной версии.
pub fn check() -> Result<Option<Release>, String> {
    if !AVAILABLE {
        return Ok(None);
    }
    let api = REPOSITORY.replace("https://github.com/", "https://api.github.com/repos/");
    let resp = client()?
        .get(format!("{api}/releases/latest"))
        .send()
        .map_err(|e| crate::config::chain(&e))?;
    // 404 — релизов ещё нет.
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !resp.status().is_success() {
        return Err(format!("GitHub: HTTP {}", resp.status()));
    }
    let v: serde_json::Value = resp.json().map_err(|e| e.to_string())?;
    parse_release(&v)
}

fn executable(asset: &serde_json::Value, tag: &str) -> Option<(String, u64, String)> {
    let path = format!("{}/download/{tag}/{ASSET}", releases_url());
    if asset.get("name")?.as_str()? != ASSET
        || asset.get("browser_download_url")?.as_str()? != path
        || asset.get("state").is_some_and(|s| s != "uploaded")
    {
        return None;
    }
    let size = asset.get("size")?.as_u64()?;
    let sha = asset.get("digest")?.as_str()?.strip_prefix("sha256:")?;
    if size == 0 || sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((path, size, sha.to_ascii_lowercase()))
}

fn parse_release(v: &serde_json::Value) -> Result<Option<Release>, String> {
    if v.get("draft")
        .is_some_and(|state| state.as_bool() != Some(false))
        || v.get("prerelease")
            .is_some_and(|state| state.as_bool() != Some(false))
    {
        return Ok(None);
    }
    let tag = v
        .get("tag_name")
        .and_then(|t| t.as_str())
        .ok_or("в релизе нет версии")?;
    let (Some(latest), Some(current)) =
        (parse_version(tag), parse_version(env!("CARGO_PKG_VERSION")))
    else {
        return Err(format!("непонятная версия {tag}"));
    };
    if latest <= current {
        return Ok(None);
    }
    let assets = v
        .get("assets")
        .and_then(|a| a.as_array())
        .map(Vec::as_slice)
        .unwrap_or_default();
    if cfg!(target_os = "macos")
        && !assets.iter().any(|a| {
            a.get("name").and_then(|n| n.as_str())
                == Some(concat!(env!("CARGO_PKG_NAME"), "-macos-arm64.dmg"))
                && a.get("state").is_none_or(|s| s == "uploaded")
                && a.get("size")
                    .and_then(|s| s.as_u64())
                    .is_some_and(|n| n > 0)
        })
    {
        return Ok(None);
    }
    let exe = if cfg!(all(windows, target_arch = "x86_64")) {
        assets.iter().find_map(|asset| executable(asset, tag))
    } else {
        None
    };
    Ok(Some(Release {
        version: tag.trim_start_matches('v').to_string(),
        page: format!("{}/tag/{tag}", releases_url()),
        exe,
    }))
}

fn old_path(exe: &Path) -> PathBuf {
    exe.with_extension("old.exe")
}

/// Скачать новый exe, проверить и поставить на место запущенного. Долго: звать из фонового
/// потока. После успеха нужно запустить [`relaunch`] и закрыться.
pub fn install(r: &Release) -> Result<PathBuf, String> {
    let (url, size, sha) = r.exe.as_ref().ok_or("у релиза нет exe")?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut response = client()?
        .get(url)
        .timeout(Duration::from_secs(600))
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|e| crate::config::chain(&e))?;
    let dir = exe.parent().ok_or("Недоступен каталог программы")?;
    let mut new = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    verify_stream(&mut response, new.as_file_mut(), *size, sha)?;
    new.as_file_mut().sync_all().map_err(|e| e.to_string())?;
    replace(&exe, new, sha)?;
    Ok(exe)
}

struct Pending {
    dir: PathBuf,
    previous: PathBuf,
    receipt: PathBuf,
}

fn digest(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash).map_err(|e| e.to_string())?;
    Ok(format!("{:x}", hash.finalize()))
}

impl Pending {
    fn for_exe(exe: &Path) -> Result<Self, String> {
        let name = exe.file_name().ok_or("Нет имени приложения")?;
        let mut path = exe.as_os_str().to_owned();
        path.push(".update");
        let dir = PathBuf::from(path);
        Ok(Self {
            previous: old_path(&dir.join(name)),
            receipt: dir.join("checksums"),
            dir,
        })
    }

    fn prepare(exe: &Path, next: &str) -> Result<Self, String> {
        let previous = digest(exe)?;
        let saved = Self::for_exe(exe)?;
        std::fs::create_dir(&saved.dir).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                "Предыдущее обновление ещё не завершено".to_owned()
            } else {
                e.to_string()
            }
        })?;
        let mut file = std::fs::File::create_new(&saved.receipt).map_err(|e| {
            let _ = std::fs::remove_dir(&saved.dir);
            e.to_string()
        })?;
        let hashes = format!("{previous}{next}");
        if let Err(e) =
            std::io::Write::write_all(&mut file, hashes.as_bytes()).and_then(|_| file.sync_all())
        {
            drop(file);
            saved.finish();
            return Err(e.to_string());
        }
        Ok(saved)
    }

    fn verify(&self, exe: &Path) -> Result<(), String> {
        fn matches(path: &Path, accept: impl FnOnce(&std::fs::Metadata) -> bool) -> bool {
            path.symlink_metadata().is_ok_and(|meta| {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if meta.file_attributes() & 0x400 != 0 {
                        return false;
                    }
                }
                accept(&meta)
            })
        }
        if !matches(&self.dir, std::fs::Metadata::is_dir)
            || !matches(&self.previous, std::fs::Metadata::is_file)
            || !matches(exe, std::fs::Metadata::is_file)
            || !matches(&self.receipt, |m| m.is_file() && m.len() == 128)
        {
            return Err("Не найдена резервная копия обновления".into());
        }
        let receipt = std::fs::read(&self.receipt).map_err(|e| e.to_string())?;
        if receipt != format!("{}{}", digest(&self.previous)?, digest(exe)?).as_bytes() {
            return Err("Файлы обновления изменились".into());
        }
        Ok(())
    }

    fn finish(&self) {
        let _ = std::fs::remove_file(&self.receipt);
        let _ = std::fs::remove_dir(&self.dir);
    }

    fn discard(&self, exe: &Path) -> Result<bool, String> {
        self.verify(exe)?;
        if std::fs::remove_file(&self.previous).is_err() {
            return Ok(false);
        }
        self.finish();
        Ok(true)
    }
}

fn replace(exe: &Path, new: tempfile::NamedTempFile, sha: &str) -> Result<(), String> {
    let saved = Pending::prepare(exe, sha)?;
    if let Err(e) = std::fs::rename(exe, &saved.previous) {
        saved.finish();
        return Err(format!("Не удалось заменить приложение: {e}"));
    }
    if let Err(e) = new.persist_noclobber(exe) {
        if !matches!(exe.symlink_metadata(),Err(err) if err.kind()==std::io::ErrorKind::NotFound) {
            return Err(format!(
                "Путь приложения уже занят. Предыдущая версия сохранена в {}",
                saved.previous.display()
            ));
        }
        std::fs::rename(&saved.previous, exe).map_err(|err| {
            format!(
                "Не удалось восстановить {}: {err}",
                saved.previous.display()
            )
        })?;
        saved.finish();
        return Err(format!("Не удалось заменить приложение: {}", e.error));
    }
    Ok(())
}

fn verify_stream(
    r: &mut impl std::io::Read,
    w: &mut impl std::io::Write,
    size: u64,
    sha: &str,
) -> Result<(), String> {
    let mut hash = Sha256::new();
    let mut received = 0u64;
    let mut data = [0u8; 65536];
    loop {
        let n = r.read(&mut data).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        received += n as u64;
        if received > size {
            return Err("Размер файла превышает ожидаемый".into());
        }
        hash.update(&data[..n]);
        w.write_all(&data[..n]).map_err(|e| e.to_string())?;
    }
    if received != size || format!("{:x}", hash.finalize()) != sha {
        return Err("Файл обновления повреждён".into());
    }
    Ok(())
}

pub fn rollback(exe: &Path) -> Result<(), String> {
    let saved = Pending::for_exe(exe)?;
    saved.verify(exe)?;
    let candidate = tempfile::tempdir_in(exe.parent().ok_or("Нет папки приложения")?)
        .map_err(|e| e.to_string())?;
    let failed = candidate.path().join("failed.exe");
    std::fs::rename(exe, &failed).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::rename(&saved.previous, exe) {
        std::fs::rename(&failed, exe)
            .map_err(|err| format!("Восстановление не удалось: {e}, {err}"))?;
        return Err(e.to_string());
    }
    saved.finish();
    Ok(())
}

pub fn relaunch(exe: &Path) -> Result<(), String> {
    std::process::Command::new(exe)
        .arg(AFTER_UPDATE)
        .spawn()
        .map(|_| ())
        .map_err(|e| match rollback(exe) {
            Ok(()) => format!("Новая версия не запустилась: {e}"),
            Err(err) => format!("Ошибка запуска: {e}. Ошибка восстановления: {err}"),
        })
}

/// Убрать exe прошлой версии, оставшийся после обновления. Старый процесс может ещё
/// завершаться и держать файл, поэтому пробуем несколько раз в фоне.
pub fn cleanup() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Ok(saved) = Pending::for_exe(&exe) else {
        return;
    };
    if !saved.dir.exists() {
        return;
    }
    std::thread::spawn(move || {
        for _ in 0..10 {
            if !matches!(saved.discard(&exe), Ok(false)) {
                return;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_stream_checks_size_digest_and_rollback() {
        let bytes = b"release";
        let sha = format!("{:x}", Sha256::digest(bytes));
        let mut out = Vec::new();
        verify_stream(&mut &bytes[..], &mut out, 7, &sha).unwrap();
        assert_eq!(out, bytes);
        for (size, digest) in [(6, sha.as_str()), (8, &sha), (7, "wrong")] {
            assert!(verify_stream(&mut &bytes[..], &mut Vec::new(), size, digest).is_err());
        }
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("test.exe");
        std::fs::write(&exe, b"working").unwrap();
        stage(&exe, b"broken").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"broken");
        rollback(&exe).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"working");
        assert!(!Pending::for_exe(&exe).unwrap().dir.exists());
    }

    fn stage(exe: &Path, data: &[u8]) -> Result<(), String> {
        let mut next = tempfile::NamedTempFile::new_in(exe.parent().unwrap()).unwrap();
        std::io::Write::write_all(&mut next, data).unwrap();
        replace(exe, next, &format!("{:x}", Sha256::digest(data)))
    }

    #[test]
    fn only_a_verified_update_can_remove_its_own_previous_file() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("Мой плеер.exe");
        let other = old_path(&exe);
        let pending = Pending::for_exe(&exe).unwrap();
        std::fs::write(&exe, b"original").unwrap();
        std::fs::write(&other, b"unrelated").unwrap();
        assert!(pending.discard(&exe).is_err());
        assert!(rollback(&exe).is_err());
        stage(&exe, b"updated").unwrap();
        assert!(stage(&exe, b"not-now").is_err());
        assert_eq!(std::fs::read(&pending.previous).unwrap(), b"original");
        assert_eq!(std::fs::read(&exe).unwrap(), b"updated");
        assert!(pending.discard(&exe).unwrap());
        assert!(!pending.dir.exists());
        assert_eq!(std::fs::read(&other).unwrap(), b"unrelated");
        assert_eq!(std::fs::read(&exe).unwrap(), b"updated");
    }

    #[test]
    fn a_failed_launch_restores_the_original_program() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("player.exe");
        std::fs::write(&exe, b"original").unwrap();
        stage(&exe, b"invalid program").unwrap();
        assert!(relaunch(&exe).is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"original");
        assert!(!Pending::for_exe(&exe).unwrap().dir.exists());
    }

    #[test]
    fn changed_files_cannot_be_removed_or_restored_as_an_update() {
        for n in 0..3 {
            let dir = tempfile::tempdir().unwrap();
            let exe = dir.path().join("player.exe");
            std::fs::write(&exe, b"old").unwrap();
            stage(&exe, b"new").unwrap();
            let saved = Pending::for_exe(&exe).unwrap();
            let changed = [&exe, &saved.previous, &saved.receipt][n];
            std::fs::write(changed, b"unrelated").unwrap();
            assert!(saved.discard(&exe).is_err());
            assert!(rollback(&exe).is_err());
            assert_eq!(std::fs::read(changed).unwrap(), b"unrelated");
            assert!(saved.previous.is_file() && saved.receipt.is_file() && exe.is_file());
        }
    }

    #[test]
    fn update_directory_is_never_reused_or_removed_recursively() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("app.exe");
        std::fs::write(&exe, b"original").unwrap();
        let saved = Pending::for_exe(&exe).unwrap();
        std::fs::create_dir(&saved.dir).unwrap();
        std::fs::write(&saved.previous, b"unrelated").unwrap();
        assert!(stage(&exe, b"next").is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"original");
        assert_eq!(std::fs::read(&saved.previous).unwrap(), b"unrelated");
        let second = dir.path().join("second.exe");
        std::fs::write(&second, b"old").unwrap();
        stage(&second, b"updated").unwrap();
        let saved = Pending::for_exe(&second).unwrap();
        let other = saved.dir.join("keep.txt");
        std::fs::write(&other, b"keep").unwrap();
        assert!(saved.discard(&second).unwrap());
        assert_eq!(std::fs::read(&other).unwrap(), b"keep");
        assert!(!saved.previous.exists() && !saved.receipt.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_cannot_substitute_for_the_previous_program() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("app.exe");
        std::fs::write(&exe, b"old").unwrap();
        stage(&exe, b"updated").unwrap();
        let saved = Pending::for_exe(&exe).unwrap();
        let target = dir.path().join("elsewhere");
        std::fs::rename(&saved.previous, &target).unwrap();
        std::os::unix::fs::symlink(&target, &saved.previous).unwrap();
        assert!(saved.discard(&exe).is_err());
        assert!(rollback(&exe).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert_eq!(std::fs::read(&exe).unwrap(), b"updated");
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("v0.2.0"), Some((0, 2, 0)));
        assert_eq!(parse_version("1.10"), Some((1, 10, 0)));
        assert!(parse_version("v0.10.0") > parse_version("0.9.9"));
        for s in [
            "latest",
            "vv1.0.0",
            "1.2.3-beta",
            "1.2.3.4",
            "1.2-15",
            "1.2.",
            "1.+2.3",
            "v1.2/3",
        ] {
            assert_eq!(parse_version(s), None);
        }
    }

    #[test]
    fn only_a_complete_release_for_this_project_is_installable() {
        let tag = "v1000.20.1";
        let url = format!("{}/download/{tag}/{ASSET}", releases_url());
        let hash = "A8".repeat(32);
        let asset = serde_json::json!({
            "name": ASSET, "size": 1536, "digest":format!("sha256:{hash}"),
            "state":"uploaded","browser_download_url":url,
        });
        let file = executable(&asset, tag).unwrap();
        assert_eq!(file, (url, 1536, hash.to_ascii_lowercase()));
        for (field, bad) in [
            ("size", serde_json::json!(0)),
            ("state", "starter".into()),
            ("digest", "sha256:0011".into()),
            ("digest", format!("sha256:{}", "xx".repeat(32)).into()),
            (
                "browser_download_url",
                "https://example.org/music-rust.exe".into(),
            ),
            (
                "browser_download_url",
                format!("{}/download/v0.1.1/{ASSET}", releases_url()).into(),
            ),
        ] {
            let mut other = asset.clone();
            other[field] = bad;
            assert!(executable(&other, tag).is_none());
        }
        let mut release = serde_json::json!({
            "tag_name": tag, "html_url":"https://example.org/", "draft":false,"prerelease":false,
            "assets":[asset,{"name":"music-rust-macos-arm64.dmg","state":"uploaded","size":1000}]
        });
        let result = parse_release(&release).unwrap().unwrap();
        assert_eq!(result.version, "1000.20.1");
        assert_eq!(result.page, format!("{}/tag/{tag}", releases_url()));
        assert_eq!(
            result.exe.is_some(),
            cfg!(all(windows, target_arch = "x86_64"))
        );
        for field in ["draft", "prerelease"] {
            release[field] = true.into();
            assert!(parse_release(&release).unwrap().is_none());
            release[field] = false.into();
        }
        release["assets"][0]["digest"] = serde_json::Value::Null;
        assert!(parse_release(&release).unwrap().unwrap().exe.is_none());
        release["assets"][1]["size"] = 0.into();
        assert_eq!(
            parse_release(&release).unwrap().is_none(),
            cfg!(target_os = "macos")
        );
        release["tag_name"] = env!("CARGO_PKG_VERSION").into();
        assert!(parse_release(&release).unwrap().is_none());
        release["tag_name"] = "v1000.0.1-alpha".into();
        assert!(parse_release(&release).is_err());
    }

    #[test]
    fn paths() {
        assert_eq!(
            old_path(Path::new(r"C:\a\music-rust.exe")),
            Path::new(r"C:\a\music-rust.old.exe")
        );
        assert_eq!(ASSET, "music-rust.exe");
    }
}
