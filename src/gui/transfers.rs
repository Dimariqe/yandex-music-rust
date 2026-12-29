mod http;
mod validation;

use super::*;
use crate::{audio_decoder::Decoder, player::TrackSequence, stream::Buf};
use std::collections::{HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use tempfile::{NamedTempFile, TempPath};

#[derive(Debug)]
enum Failure {
    Interrupted(String),
    Failed(String),
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl Failure {
    fn message(self) -> String {
        match self {
            Self::Interrupted(s) | Self::Failed(s) => s,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Origin {
    Playback,
    Replacement,
    Stream,
    Lossless,
}

#[derive(Default)]
struct Ticket {
    load: crate::stream::Load,
    completed: std::sync::Mutex<Completed>,
    progress: std::sync::Mutex<(usize, f32)>,
    changed: AtomicBool,
    reader: std::sync::Mutex<Option<crate::stream::ReadCancel>>,
    files: std::sync::Mutex<Vec<Staged>>,
}

impl Ticket {
    fn cancelled(&self) -> bool {
        self.load.cancelled()
    }

    fn cancel(&self) {
        self.load.cancel();
        if let Some(reader) = self.reader.lock().unwrap().take() {
            reader.cancel();
        }
        self.files.lock().unwrap().clear();
    }

    fn check(&self) -> Result<(), String> {
        if self.cancelled() {
            return Err("Скачивание остановлено".into());
        }
        Ok(())
    }

    fn stage(&self, dir: &Path) -> Result<Part<'_>, String> {
        self.check()?;
        let (file, path) = NamedTempFile::new_in(dir)
            .map_err(|e| format!("Нет доступа к папке: {e}"))?
            .into_parts();
        let file = Arc::new(file);
        let part = Part {
            owner: self,
            path: path.to_path_buf(),
            handle: Arc::downgrade(&file),
        };
        let mut files = self.files.lock().unwrap();
        self.check()?;
        files.push(Staged { file, path });
        Ok(part)
    }
}

struct Staged {
    file: Arc<std::fs::File>,
    path: TempPath,
}

struct Part<'a> {
    owner: &'a Ticket,
    path: PathBuf,
    handle: std::sync::Weak<std::fs::File>,
}

impl Write for Part<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self.active()?).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.active()?).flush()
    }
}

impl Part<'_> {
    fn active(&self) -> io::Result<Arc<std::fs::File>> {
        self.handle
            .upgrade()
            .filter(|_| !self.owner.cancelled())
            .ok_or_else(|| io::Error::other("Скачивание остановлено"))
    }

    fn take(&self, files: &mut Vec<Staged>) -> Option<Staged> {
        let i = files
            .iter()
            .position(|f| Arc::as_ptr(&f.file) == self.handle.as_ptr())?;
        Some(files.swap_remove(i))
    }

    fn publish(self, mut path: PathBuf) -> Result<PathBuf, String> {
        self.owner.check()?;
        let ext =
            validation::verified(&self.path).ok_or("Не удалось прочитать аудиофайл целиком")?;
        path.set_extension(ext);
        let result = {
            let mut files = self.owner.files.lock().unwrap();
            self.owner.check()?;
            let Staged { file, path: temp } =
                self.take(&mut files).ok_or("Скачивание остановлено")?;
            drop(file);
            temp.persist_noclobber(&path)
        };
        match result {
            Ok(()) => Ok(path),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists && valid_file(&path) => {
                Ok(path)
            }
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                Err("По этому пути уже есть другой файл. Проверьте папку".into())
            }
            Err(e) => Err(format!("Не удалось сохранить файл: {}", e.error)),
        }
    }
}

impl Drop for Part<'_> {
    fn drop(&mut self) {
        self.take(&mut self.owner.files.lock().unwrap());
    }
}

struct Progress<'a> {
    stop: &'a Ticket,
    report: &'a mut dyn FnMut(f32),
}

impl Progress<'_> {
    fn check(&self) -> Result<(), String> {
        self.stop.check()
    }

    fn delay(&self, seconds: u64) -> Result<(), String> {
        for _ in 0..seconds * 10 {
            self.check()?;
            std::thread::sleep(Duration::from_millis(100));
        }
        self.check()
    }

    fn copy(
        &mut self,
        mut input: impl Read,
        mut out: impl Write,
        expected: Option<u64>,
    ) -> Result<u64, Failure> {
        let mut bytes = vec![0; 64 << 10];
        let mut total = 0u64;
        loop {
            self.check()?;
            let n = match input.read(&mut bytes) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(Failure::Interrupted(format!("Чтение прервалось: {e}"))),
            };
            self.check()?;
            out.write_all(&bytes[..n])
                .map_err(|e| format!("Не удалось записать файл: {e}"))?;
            total += n as u64;
            if let Some(size) = expected.filter(|&s| s > 0) {
                (self.report)((total as f32 / size as f32).min(1.0));
            }
        }
        self.check()?;
        if expected.is_some_and(|size| size != total) {
            return Err(Failure::Interrupted("Файл загрузился не полностью".into()));
        }
        if total == 0 {
            return Err(Failure::Interrupted("Получен пустой файл".into()));
        }
        Ok(total)
    }
}

fn audio_ext(b: &[u8]) -> Option<&'static str> {
    Some(match b {
        [b'I', b'D', b'3', ..] => "mp3",
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => "m4a",
        [b'f', b'L', b'a', b'C', ..] => "flac",
        [b'O', b'g', b'g', b'S', ..] => "ogg",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'A', b'V', b'E', ..] => "wav",
        [0xFF, x, ..] if x & 0xF6 == 0xF0 => "aac",
        [0xFF, x, ..] if x & 0xE6 == 0xE2 => "mp3",
        _ => return None,
    })
}

fn track_file_stem(t: &Track) -> String {
    let version = if t.version.is_empty() {
        String::new()
    } else {
        format!(" ({})", t.version)
    };
    let mut name = file_name_max(&format!("{} — {}{version}", t.artists, t.title), 120);
    let id = file_name_max(&t.id, 32);
    let suffix = format!(" [{id}]");
    while name.len() + suffix.len() + " (без цензуры).flac".len() > 255 {
        name.pop();
    }
    name + &suffix
}

fn valid_file(path: &Path) -> bool {
    validation::verified(path).is_some()
}

fn existing_audio(dir: &Path, stem: &str, flac: bool) -> Option<PathBuf> {
    ["flac", "mp3", "m4a", "aac", "wav", "ogg"]
        .iter()
        .take(if flac { 1 } else { 6 })
        .map(|ext| dir.join(format!("{stem}.{ext}")))
        .find(|path| valid_file(path))
}

fn reusable_audio(buf: &Arc<Buf>, flac: bool, catalog_only: bool) -> bool {
    let mut header = [0; 4];
    !buf.failed()
        && (!flac
            || catalog_only
            || (buf.reader().read_exact(&mut header).is_ok() && &header == b"fLaC"))
}

struct Destination<'a> {
    dir: &'a Path,
    track: &'a Track,
    stem: String,
}

impl Destination<'_> {
    fn write(
        &self,
        mut input: impl Read,
        expected: Option<u64>,
        origin: Origin,
        progress: &mut Progress<'_>,
    ) -> Result<PathBuf, Failure> {
        progress.check()?;
        let mut head = [0; 16];
        input
            .read_exact(&mut head)
            .map_err(|_| Failure::Interrupted("Неполный аудиофайл".into()))?;
        let ext =
            audio_ext(&head).ok_or_else(|| "Получен файл неизвестного формата".to_string())?;
        let suffix = if origin == Origin::Replacement {
            " (без цензуры)"
        } else {
            ""
        };
        let stem = format!("{}{suffix}", self.stem);
        let path = self.dir.join(format!("{stem}.{ext}"));
        let remux = origin == Origin::Lossless && ext == "m4a";
        if !remux && valid_file(&path) {
            return Ok(path);
        }
        let add_tag = origin != Origin::Replacement
            && ext == "mp3"
            && (origin != Origin::Playback || !head.starts_with(b"ID3"));
        let t = self.track;
        progress.check()?;
        let cover = if remux || add_tag {
            t.cover_url(400).and_then(|u| progress.stop.cover(&u))
        } else {
            None
        };
        progress.check()?;
        let title = if t.version.is_empty() {
            t.title.clone()
        } else {
            format!("{} ({})", t.title, t.version)
        };
        let tags = crate::tags::Tags {
            title: &title,
            artist: &t.artists,
            album: &t.album_title,
            year: t.year,
            track: t.position,
            cover: cover.as_deref(),
        };
        let mut stage = progress.stop.stage(self.dir)?;
        let mut bytes = head.as_slice().chain(input);
        let mut left = expected;
        if add_tag {
            let skip = crate::tags::existing_id3_len(&head) as u64;
            if skip > 0 {
                if skip > 16 << 20 || expected.is_some_and(|n| n <= skip) {
                    return Err(Failure::Failed("Повреждены теги записи".into()));
                }
                let mut strip = Progress {
                    stop: progress.stop,
                    report: &mut |_| {},
                };
                strip.copy((&mut bytes).take(skip), io::sink(), Some(skip))?;
                left = expected.map(|n| n - skip);
            }
            stage
                .write_all(&crate::tags::id3(&tags))
                .map_err(|e| format!("Не удалось записать теги: {e}"))?;
        }
        progress.copy(bytes, &mut stage, left)?;
        progress.check()?;
        if remux {
            let output = progress.stop.stage(self.dir)?;
            {
                let src = stage.active().map_err(|e| e.to_string())?;
                let dst = output.active().map_err(|e| e.to_string())?;
                crate::flac::from_mp4(&src, &dst, crate::tags::flac_blocks(&tags), || {
                    progress.stop.cancelled()
                })
                .map_err(|e| format!("Не удалось сохранить FLAC: {e}"))?;
            }
            return output
                .publish(self.dir.join(format!("{stem}.flac")))
                .map_err(Into::into);
        }
        stage
            .active()
            .and_then(|file| file.sync_all())
            .map_err(|e| format!("Не удалось записать файл: {e}"))?;
        stage.publish(path).map_err(Into::into)
    }

    fn save_buffer(&self, buf: &Arc<Buf>, progress: &mut Progress<'_>) -> Result<PathBuf, String> {
        use symphonia::core::io::MediaSource;
        let reader = {
            let mut active = progress.stop.reader.lock().unwrap();
            progress.check()?;
            let (reader, cancel) = buf.interruptible();
            *active = Some(cancel);
            reader
        };
        let size = reader.byte_len();
        let origin = if buf.replacement {
            Origin::Replacement
        } else {
            Origin::Playback
        };
        let result = self.write(reader, size, origin, progress);
        progress.stop.reader.lock().unwrap().take();
        result.map_err(Failure::message)
    }
}

fn save_track(
    api: &Api,
    dir: &Path,
    t: &Track,
    flac: bool,
    audio: Option<Arc<Buf>>,
    enabled: bool,
    progress: &mut Progress<'_>,
) -> Result<PathBuf, String> {
    progress.check()?;
    if t.local.is_some() {
        return Err("Трек хранится на устройстве".into());
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("Нет доступа к папке: {e}"))?;
    let dest = Destination {
        dir,
        track: t,
        stem: track_file_stem(t),
    };
    let replacement = enabled
        && (t.catalog_only
            || audio.as_ref().is_some_and(|b| b.replacement)
            || crate::anticensor::has_recording(&t.id));
    if let Some(path) = if replacement {
        existing_audio(
            dir,
            &format!("{} (без цензуры)", dest.stem),
            flac && !t.catalog_only,
        )
    } else {
        existing_audio(dir, &dest.stem, flac)
    } {
        return Ok(path);
    }
    progress.check()?;
    let audio = audio.filter(|b| !b.replacement || enabled).or_else(|| {
        if !enabled {
            return None;
        }
        crate::anticensor::replacement_audio(&t.id, Duration::from_secs(2)).map(|(buf, _)| buf)
    });
    if let Some(buf) = audio
        .as_ref()
        .filter(|b| reusable_audio(b, flac, t.catalog_only))
    {
        return dest.save_buffer(buf, progress);
    }
    if t.catalog_only {
        return Err("Запись недоступна в каталоге".into());
    }
    let mut last = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            progress.delay(2 * attempt)?;
        }
        progress.check()?;
        let (url, origin) = if flac {
            match api.flac_url(&t.id, &progress.stop.load) {
                Ok(Some(url)) => (Ok(url), Origin::Lossless),
                Ok(None) => {
                    if let Some(buf) = audio.as_ref().filter(|b| !b.failed()) {
                        return dest.save_buffer(buf, progress);
                    }
                    if let Some(path) = existing_audio(dir, &dest.stem, false) {
                        return Ok(path);
                    }
                    (api.stream_url(&t.id, &progress.stop.load), Origin::Stream)
                }
                Err(e) => (Err(e), Origin::Lossless),
            }
        } else {
            (api.stream_url(&t.id, &progress.stop.load), Origin::Stream)
        };
        progress.check()?;
        let mut response = match url.and_then(|url| progress.stop.open(&url)) {
            Ok(r) => r,
            Err(e) => {
                last = e;
                continue;
            }
        };
        let len = response.content_length();
        match dest.write(&mut response, len, origin, progress) {
            Err(Failure::Interrupted(e)) => last = e,
            res => return res.map_err(Failure::message),
        }
    }
    Err(last)
}

#[derive(Default)]
struct Completed {
    saved: usize,
    failed: Vec<usize>,
    problem: Option<&'static str>,
}

#[derive(Clone)]
struct Batch {
    folder: Option<String>,
    tracks: TrackSequence,
    flac: bool,
    enabled: bool,
}

fn download_key(track: &Track) -> (&str, &str, &str, &str, bool) {
    (
        &track.id,
        &track.artists,
        &track.title,
        &track.version,
        track.catalog_only,
    )
}

impl Batch {
    fn same_destination(&self, other: &Self) -> bool {
        self.folder == other.folder && self.flac == other.flac && self.enabled == other.enabled
    }

    fn retain(&mut self, mut keep: impl FnMut(&Track) -> bool) {
        let indices: Vec<_> = self
            .tracks
            .iter()
            .enumerate()
            .filter_map(|(i, track)| keep(track).then_some(i))
            .collect();
        if indices.len() != self.len() {
            self.tracks = self.tracks.subset(indices.into_iter());
        }
    }

    fn directory(&self, mut root: PathBuf) -> PathBuf {
        if let Some(name) = &self.folder {
            root.push(file_name(name));
        }
        root
    }

    fn len(&self) -> usize {
        self.tracks.len()
    }

    fn run(
        &self,
        stop: &Ticket,
        mut save: impl FnMut(&Track, &mut Progress<'_>) -> Result<PathBuf, String>,
        mut notify: impl FnMut(usize, f32, &str),
    ) -> Outcome {
        for (i, t) in self.tracks.iter().enumerate() {
            let mut last_update = None;
            let mut report = |fraction| {
                let now = Instant::now();
                if last_update
                    .is_none_or(|last| now.duration_since(last) >= Duration::from_millis(150))
                {
                    notify(i, fraction, &t.title);
                    last_update = Some(now);
                }
            };
            report(0.0);
            let mut progress = Progress {
                stop,
                report: &mut report,
            };
            match progress.check().and_then(|_| save(t, &mut progress)) {
                Ok(_) => {
                    stop.completed.lock().unwrap().saved += 1;
                    stop.changed.store(true, Ordering::Release);
                }
                Err(_) if stop.cancelled() => break,
                Err(e) => {
                    let mut done = stop.completed.lock().unwrap();
                    done.problem.get_or_insert_with(|| problem_label(&e));
                    done.failed.push(i);
                }
            }
        }
        self.outcome(stop)
    }

    fn outcome(&self, ticket: &Ticket) -> Outcome {
        let done = ticket.completed.lock().unwrap();
        let saved = done.saved;
        let problem = done.problem;
        let failed = done.failed.len();
        let pending = if saved == self.len() {
            None
        } else if saved == 0 {
            Some(self.clone())
        } else {
            let failures = done.failed.clone();
            drop(done);
            let indices = failures.into_iter().chain(saved + failed..self.len());
            Some(Self {
                tracks: self.tracks.subset(indices),
                ..self.clone()
            })
        };
        Outcome {
            saved,
            failed,
            problem,
            pending,
        }
    }
}

fn problem_label(error: &str) -> &'static str {
    if error.starts_with("Нет доступа к папке")
        || error.starts_with("Не удалось записать")
        || error.starts_with("Не удалось сохранить")
    {
        "Проверьте доступ к папке и место на диске"
    } else if error.starts_with("По этому пути") {
        "Проверьте одноимённый файл в папке"
    } else if error.starts_with("HTTP 401") || error.starts_with("HTTP 403") {
        "Проверьте доступ к записи"
    } else if error.starts_with("сеть") || error.starts_with("Чтение прервалось")
    {
        "Проверьте подключение к сети"
    } else {
        "Не удалось получить аудиофайл"
    }
}

#[derive(Default)]
struct Outcome {
    saved: usize,
    failed: usize,
    pending: Option<Batch>,
    problem: Option<&'static str>,
}

#[derive(Default)]
pub(super) struct State {
    active: Option<Arc<Ticket>>,
    queue: VecDeque<Batch>,
    retry: VecDeque<Batch>,
    failed_jobs: VecDeque<Batch>,
    displayed: Option<(usize, usize, u32)>,
    total: usize,
    saved: usize,
    failed: usize,
    problem: Option<&'static str>,
}

impl State {
    pub(super) fn running(&self) -> bool {
        self.active.is_some()
    }

    pub(super) fn stop(&self) {
        if let Some(flag) = &self.active {
            flag.cancel();
        }
    }

    pub(super) fn reset(&mut self) {
        self.stop();
        *self = Self::default();
    }

    pub(super) fn take_changes(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|t| t.changed.swap(false, Ordering::AcqRel))
    }

    fn interrupt(&self) -> Option<Outcome> {
        let ticket = self.active.as_ref()?;
        ticket.cancel();
        Some(self.queue.front()?.outcome(ticket))
    }

    fn owns(&self, flag: &Arc<Ticket>) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, flag))
    }

    fn add(&mut self, mut job: Batch) -> usize {
        let mut requested: HashSet<_> = job.tracks.iter().map(download_key).collect();
        for batch in self.queue.iter().filter(|b| b.same_destination(&job)) {
            for track in batch.tracks.iter() {
                requested.remove(&download_key(track));
                if requested.is_empty() {
                    return 0;
                }
            }
        }
        let count = requested.len();
        if count == 0 {
            return 0;
        }
        if !self.running() && self.queue.is_empty() {
            self.total = 0;
            self.saved = 0;
            self.failed = 0;
            self.problem = None;
        }
        let replace = |queue: &mut VecDeque<Batch>| {
            let mut replaced = 0;
            queue.retain_mut(|batch| {
                if batch.same_destination(&job) {
                    let before = batch.len();
                    batch.retain(|track| !requested.contains(&download_key(track)));
                    replaced += before - batch.len();
                }
                batch.len() > 0
            });
            replaced
        };
        replace(&mut self.retry);
        let retried = replace(&mut self.failed_jobs);
        if retried > 0 {
            self.total -= retried;
            self.failed -= retried;
            self.problem = None;
        }
        if count != job.len() {
            let indices = job
                .tracks
                .iter()
                .enumerate()
                .filter_map(|(i, track)| requested.remove(&download_key(track)).then_some(i));
            job.tracks = job.tracks.subset(indices);
        }
        self.total += count;
        self.queue.push_back(job);
        count
    }

    pub(super) fn progress(&mut self) -> Option<(SharedString, f32)> {
        let (index, fraction) = *self.active.as_ref()?.progress.try_lock().ok()?;
        let at = self.saved + self.failed + index;
        let key = (at, self.total, fraction.to_bits());
        if self.displayed == Some(key) {
            return None;
        }
        let track = self.queue.front()?.tracks.get(index)?;
        self.displayed = Some(key);
        let status = format!("{} из {} · {}", at + 1, self.total, track.title);
        Some((
            status.into(),
            ((at as f32 + fraction) / self.total as f32).clamp(0.0, 1.0),
        ))
    }

    fn resume(&mut self) -> bool {
        if self.running() || self.retry.is_empty() {
            return false;
        }
        let retry = std::mem::take(&mut self.retry);
        self.reset();
        self.total = retry.iter().map(Batch::len).sum();
        self.queue = retry;
        true
    }

    fn next(&mut self) -> Option<(Batch, Arc<Ticket>)> {
        if self.running() {
            return None;
        }
        let job = self.queue.front()?.clone();
        let flag = Arc::new(Ticket::default());
        self.displayed = None;
        self.active = Some(flag.clone());
        Some((job, flag))
    }

    fn complete(&mut self, outcome: Outcome) -> bool {
        let stopped = self.active.take().is_some_and(|v| v.cancelled());
        self.queue.pop_front();
        self.saved += outcome.saved;
        self.failed += outcome.failed;
        self.problem = self.problem.or(outcome.problem);
        if let Some(job) = outcome.pending {
            self.failed_jobs.push_back(job);
        }
        if stopped {
            self.failed_jobs.append(&mut self.queue);
        }
        if self.queue.is_empty() {
            self.retry.append(&mut self.failed_jobs);
        }
        stopped && self.total > self.saved + self.failed
    }

    pub(super) fn pending(&self) -> usize {
        self.retry
            .iter()
            .chain(&self.failed_jobs)
            .map(Batch::len)
            .sum()
    }

    fn summary(&self, stopped: bool) -> String {
        if stopped {
            format!("Остановлено · сохранено {} из {}", self.saved, self.total)
        } else if self.failed > 0 {
            let hint = self.problem.unwrap_or("Повторите скачивание");
            format!(
                "Сохранено {} из {} · {}. {hint}",
                self.saved,
                self.total,
                failed_count(self.failed)
            )
        } else {
            let saved = format!("Сохранено {} из {}", self.saved, self.total);
            if self.retry.is_empty() {
                saved
            } else {
                format!("{saved} · В ожидании {}", self.pending())
            }
        }
    }
}

fn failed_count(n: usize) -> String {
    format!("{} {}", n, plural(n as u64, "ошибка", "ошибки", "ошибок"))
}

impl Ctx {
    pub(super) fn download_tracks(self: &Rc<Self>, folder: Option<&str>, tracks: Arc<[Track]>) {
        if tracks.is_empty() {
            return;
        }
        let mut st = self.st.borrow_mut();
        if st.net.is_none() {
            drop(st);
            self.toast("Для скачивания нужен вход");
            return;
        }
        let tx = &st.transfers;
        if tx.active.as_ref().is_some_and(|s| s.cancelled()) {
            drop(st);
            self.toast("Дождитесь остановки скачивания");
            return;
        }
        let queued = tx.running();
        let flac = st.cfg.download_flac;
        let added = st.transfers.add(Batch {
            folder: folder.map(str::to_owned),
            tracks: tracks.into(),
            flac,
            enabled: crate::anticensor::enabled(),
        });
        drop(st);
        if added == 0 {
            self.toast("Уже в очереди на скачивание");
            return;
        }
        let count = tracks_word(added as u64);
        if queued {
            self.toast(format!("В очереди на скачивание · {count}"));
        } else {
            self.toast(format!("Скачиваем · {count}"));
            self.start_transfer();
        }
    }

    pub(super) fn cancel_transfer(self: &Rc<Self>) {
        let partial = self.st.borrow().transfers.interrupt();
        if let Some(partial) = partial {
            self.finish_transfer(partial);
        }
    }

    pub(super) fn resume_transfer(self: &Rc<Self>) {
        let ready = self.st.borrow_mut().transfers.resume();
        if ready {
            self.start_transfer();
        }
    }

    fn start_transfer(self: &Rc<Self>) {
        let (net, dir, job, flag, before, total) = {
            let mut st = self.st.borrow_mut();
            let Some(net) = st.net.clone() else { return };
            let root = music_dir(&st.cfg);
            let tx = &mut st.transfers;
            let Some((job, flag)) = tx.next() else { return };
            (
                net,
                job.directory(root),
                job,
                flag,
                tx.saved + tx.failed,
                tx.total,
            )
        };
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_transfer_active(true);
        app.set_transfer_retry(SharedString::new());
        app.set_transfer_progress(before as f32 / total as f32);
        app.set_downloads_status(format!("Скачиваем · {before} из {total}").into());
        let player = self.player.clone();
        let playing = player
            .current_audio()
            .filter(|(id, _)| id == &job.tracks[0].id);
        let work = move || {
            let mut playing = playing.map(|(_, buf)| buf);
            let result = job.run(
                &flag,
                |t, progress| {
                    let audio = playing.take().or_else(|| {
                        player
                            .current_audio()
                            .filter(|(id, _)| id == &t.id)
                            .map(|(_, buf)| buf)
                    });
                    save_track(
                        &net.api,
                        &dir,
                        t,
                        job.flac,
                        audio,
                        job.enabled && crate::anticensor::enabled(),
                        progress,
                    )
                },
                |i, fraction, _| {
                    *flag.progress.lock().unwrap() = (i, fraction);
                },
            );
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| {
                    if c.current_session(&net) && c.st.borrow().transfers.owns(&flag) {
                        c.finish_transfer(result);
                    }
                })
            });
        };
        crate::net::transfer(work);
    }

    fn finish_transfer(self: &Rc<Self>, outcome: Outcome) {
        let mut st = self.st.borrow_mut();
        let tx = &mut st.transfers;
        let stopped = tx.complete(outcome);
        if !tx.queue.is_empty() {
            let saved = tx.saved;
            drop(st);
            self.start_transfer();
            if saved > 0 {
                if let Some(ticket) = &self.st.borrow().transfers.active {
                    ticket.changed.store(true, Ordering::Release);
                }
            }
            return;
        }
        let message = tx.summary(stopped);
        let retry = if stopped || (tx.failed == 0 && !tx.retry.is_empty()) {
            "Продолжить"
        } else if tx.failed > 0 {
            "Повторить"
        } else {
            ""
        };
        let saved = tx.saved;
        drop(st);
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_transfer_active(false);
        app.set_transfer_progress(0.0);
        app.set_transfer_retry(retry.into());
        app.set_downloads_status(message.as_str().into());
        if app.get_page() == Page::Downloads {
            if saved > 0 || stopped {
                self.refresh_downloads();
            }
        } else {
            self.toast(message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    static CONTINUE: std::sync::LazyLock<Ticket> = std::sync::LazyLock::new(Ticket::default);

    fn sample_mp3() -> Vec<u8> {
        let mut frame = vec![0; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0]);
        frame.repeat(60)
    }

    fn task(id: u32) -> Track {
        crate::api::parse_track(&serde_json::json!({"id":id,"artists":[{"name":"Артист"}],"title":format!("Трек {id}")})).unwrap()
    }

    fn batch(first: u32, last: u32) -> Batch {
        Batch {
            folder: None,
            tracks: (first..=last).map(task).collect(),
            flac: false,
            enabled: false,
        }
    }

    fn http_audio(
        data: Vec<u8>,
        size: u64,
    ) -> (
        String,
        std::sync::mpsc::Sender<()>,
        std::thread::JoinHandle<()>,
    ) {
        use std::{io::BufRead, net::TcpListener};
        let server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = server.local_addr().unwrap();
        let (close, hold) = std::sync::mpsc::channel();
        let task = std::thread::spawn(move || {
            let (mut socket, _) = server.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            for header in io::BufReader::new(&mut socket).lines() {
                let header = header.unwrap();
                assert!(!header.to_ascii_lowercase().starts_with("authorization:"));
                if header.is_empty() {
                    break;
                }
            }
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {size}\r\n\r\n"
            )
            .unwrap();
            socket.write_all(&data).unwrap();
            let _ = hold.recv_timeout(Duration::from_secs(5));
        });
        (format!("http://{addr}/synthetic"), close, task)
    }

    #[test]
    fn rejects_damaged_cover_bytes_and_keeps_complete_pictures() {
        let fetch = |data: Vec<u8>| {
            let size = data.len();
            let (url, stop, task) = http_audio(data, size as u64);
            let result = Ticket::default().cover(&url);
            drop(stop);
            task.join().unwrap();
            result
        };
        let mut bytes = io::Cursor::new(Vec::new());
        image::RgbImage::new(16, 16).write_to(&mut bytes, image::ImageFormat::Png).unwrap();
        let data = bytes.into_inner();
        assert_eq!(fetch(data.clone()), Some(data.clone()));
        assert!(fetch(data[..36].to_vec()).is_none());
        assert!(fetch(b"GIF89a".to_vec()).is_none());
        assert!(fetch(vec![0xff, 0xd8, 0xff, 0xe0, 0, 16]).is_none());
    }

    #[test]
    fn cancellation_closes_both_remux_files_while_the_producer_is_idle() {
        let dir = tempfile::tempdir().unwrap();
        let ticket = Ticket::default();
        let mut original = ticket.stage(dir.path()).unwrap();
        let mut converted = ticket.stage(dir.path()).unwrap();
        original.write_all(b"container").unwrap();
        converted.write_all(b"recording").unwrap();
        let names = dir
            .path()
            .read_dir()
            .unwrap()
            .map(|f| f.unwrap().path())
            .collect::<Vec<_>>();
        assert_eq!(names.len(), 2);
        ticket.cancel();
        for path in names {
            assert_eq!(
                std::fs::File::open(path).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
        }
        assert!(original.write_all(b"stale").is_err());
        assert!(converted.write_all(b"stale").is_err());
        assert!(converted.publish(dir.path().join("final.flac")).is_err());
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_unlinks_the_path_during_an_active_disk_operation() {
        let dir = tempfile::tempdir().unwrap();
        let ticket = Ticket::default();
        let mut part = ticket.stage(dir.path()).unwrap();
        let file = part.active().unwrap();
        ticket.cancel();
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
        assert!(part.write_all(b"stale").is_err());
        assert_eq!(file.metadata().unwrap().len(), 0);
    }

    #[test]
    fn closing_during_a_stalled_response_removes_the_pending_file() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = sample_mp3();
        let (url, close, server) = http_audio(bytes.clone(), bytes.len() as u64 * 2);
        let ticket = Ticket::default();
        let track = task(1);
        let dest = Destination {
            dir: dir.path(),
            track: &track,
            stem: track_file_stem(&track),
        };
        let (started, ready) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let handle = scope.spawn(|| {
                let resp = ticket.open(&url).unwrap();
                let len = resp.content_length();
                dest.write(
                    resp,
                    len,
                    Origin::Stream,
                    &mut Progress {
                        stop: &ticket,
                        report: &mut |value| {
                            let _ = started.send(value);
                        },
                    },
                )
            });
            assert!(ready.recv_timeout(Duration::from_secs(4)).unwrap() > 0.0);
            let part = dir
                .path()
                .read_dir()
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            assert!(part.is_file());
            ticket.cancel();
            assert!(std::fs::File::open(&part).is_err());
            assert!(ticket.stage(dir.path()).is_err());
            let deadline = Instant::now() + Duration::from_secs(1);
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            let released = handle.is_finished();
            let _ = close.send(());
            assert!(handle.join().unwrap().is_err());
            assert!(released, "worker waited for the server to close");
        });
        server.join().unwrap();
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    }

    #[test]
    fn cancellation_interrupts_response_headers_and_partial_playback_buffers() {
        use std::{io::BufRead, net::TcpListener, sync::mpsc::channel};
        let server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = server.local_addr().unwrap();
        let (seen, arrived) = channel();
        let (close, hold) = channel();
        let (ended, finished) = channel();
        let ticket = Ticket::default();
        std::thread::scope(|scope| {
            let peer = scope.spawn(move || {
                let (socket, _) = server.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut lines = io::BufReader::new(&socket).lines();
                assert!(lines.any(|l| l.unwrap().is_empty()));
                seen.send(()).unwrap();
                let _ = hold.recv_timeout(Duration::from_secs(5));
            });
            let work = scope.spawn(|| {
                let url = format!("http://{addr}/delayed-headers");
                assert!(ticket.open(&url).is_err());
                ended.send(()).unwrap();
            });
            arrived.recv_timeout(Duration::from_secs(4)).unwrap();
            ticket.cancel();
            let stopped = finished.recv_timeout(Duration::from_secs(1));
            let _ = close.send(());
            work.join().unwrap();
            peer.join().unwrap();
            assert!(stopped.is_ok());
        });

        let dir = tempfile::tempdir().unwrap();
        let bytes = sample_mp3();
        let buf = Buf::receiving(bytes.clone(), 2 * bytes.len() as u64);
        let t = task(1);
        let dest = Destination {
            dir: dir.path(),
            track: &t,
            stem: track_file_stem(&t),
        };
        let (seen, arrived) = channel();
        let (ended, finished) = channel();
        let ticket = Ticket::default();
        std::thread::scope(|scope| {
            let work = scope.spawn(|| {
                let result = dest.save_buffer(
                    &buf,
                    &mut Progress {
                        stop: &ticket,
                        report: &mut |_| {
                            let _ = seen.send(());
                        },
                    },
                );
                ended.send(result).unwrap();
            });
            arrived.recv_timeout(Duration::from_secs(2)).unwrap();
            ticket.cancel();
            assert!(finished
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .is_err());
            work.join().unwrap();
        });
        assert!(!buf.failed());
        let mut read = vec![0; bytes.len()];
        buf.reader().read_exact(&mut read).unwrap();
        assert_eq!(read, bytes);
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    }

    #[test]
    fn truncated_response_is_retryable_and_second_attempt_saves_one_complete_file() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = sample_mp3();
        let ticket = Ticket::default();
        let track = task(1);
        let dest = Destination {
            dir: dir.path(),
            track: &track,
            stem: track_file_stem(&track),
        };
        for size in [bytes.len() / 2, bytes.len()] {
            let (url, close, server) = http_audio(bytes[..size].to_vec(), bytes.len() as u64);
            drop(close);
            let resp = ticket.open(&url).unwrap();
            let len = resp.content_length();
            let result = dest.write(
                resp,
                len,
                Origin::Stream,
                &mut Progress {
                    stop: &ticket,
                    report: &mut |_| {},
                },
            );
            server.join().unwrap();
            if size < bytes.len() {
                assert!(matches!(result, Err(Failure::Interrupted(_))));
                assert_eq!(dir.path().read_dir().unwrap().count(), 0);
            } else {
                let data = std::fs::read(result.unwrap()).unwrap();
                assert_eq!(&data[crate::tags::existing_id3_len(&data)..], bytes);
                assert_eq!(dir.path().read_dir().unwrap().count(), 1);
            }
            assert!(ticket.files.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn changing_directory_after_a_write_error_preserves_only_pending_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let mut state = State::default();
        let mut album = batch(1, 3);
        album.folder = Some("Альбом/лето".to_owned());
        state.add(album);
        state.add(batch(4, 4));
        let (job, flag) = state.next().unwrap();
        assert_eq!(
            job.directory(dir.path().into()),
            dir.path().join("Альбом_лето")
        );
        let outcome = job.run(
            &flag,
            |t, p| match t.id.as_str() {
                "1" => Ok(PathBuf::new()),
                "2" => Err("Не удалось записать файл".into()),
                _ => {
                    state.stop();
                    p.check()?;
                    unreachable!()
                }
            },
            |_, _, _| {},
        );
        assert!(state.complete(outcome));
        assert_eq!(state.pending(), 3);
        assert!(state.resume());
        let mut saved = Vec::new();
        while let Some((job, flag)) = state.next() {
            let folder = job.directory(other.path().into());
            let outcome = job.run(
                &flag,
                |track, _| {
                    let path = folder.join(&track.id);
                    saved.push(path.clone());
                    Ok(path)
                },
                |_, _, _| {},
            );
            assert!(!state.complete(outcome));
        }
        assert_eq!(state.pending(), 0);
        let root = other.path();
        assert_eq!(
            saved,
            [
                root.join("Альбом_лето/2"),
                root.join("Альбом_лето/3"),
                root.join("4")
            ]
        );
    }

    #[test]
    fn another_attempt_replaces_only_the_same_pending_files() {
        let mut state = State::default();
        assert_eq!(state.add(batch(1, 4)), 4);
        let (job, flag) = state.next().unwrap();
        assert_eq!(state.add(batch(3, 5)), 1);
        assert_eq!(state.add(batch(2, 5)), 0);
        let mut album = batch(3, 3);
        album.folder = Some("Альбом".into());
        assert_eq!(state.add(album), 1);
        let mut lossless = batch(3, 3);
        lossless.flac = true;
        assert_eq!(state.add(lossless), 1);
        let outcome = job.run(
            &flag,
            |track, p| {
                if track.id == "2" {
                    state.stop();
                    p.check()?;
                }
                Ok(PathBuf::new())
            },
            |_, _, _| {},
        );
        assert!(state.complete(outcome));
        assert_eq!(state.pending(), 6);
        assert_eq!(state.add(batch(3, 4)), 2);
        assert_eq!(state.pending(), 4);
        let (job, flag) = state.next().unwrap();
        assert!(!state.complete(job.run(&flag, |_, _| Ok(PathBuf::new()), |_, _, _| {})));
        assert!(state.resume());
        let mut ids = Vec::new();
        while let Some((job, flag)) = state.next() {
            let outcome = job.run(
                &flag,
                |track, _| {
                    ids.push((track.id.clone(), job.folder.is_some(), job.flac));
                    Ok(PathBuf::new())
                },
                |_, _, _| {},
            );
            assert!(!state.complete(outcome));
        }
        assert_eq!(
            ids,
            [
                ("2".into(), false, false),
                ("5".into(), false, false),
                ("3".into(), true, false),
                ("3".into(), false, true),
            ]
        );
        assert_eq!(state.pending(), 0);
    }

    #[test]
    fn retry_during_a_later_batch_does_not_count_the_same_failure_twice() {
        let mut state = State::default();
        let mut alt = task(1);
        alt.version = "Live".into();
        let mut same = batch(1, 1);
        same.tracks = vec![task(1), task(1), alt].into();
        assert_eq!(state.add(same), 2);
        assert_eq!(state.add(batch(2, 2)), 1);
        let (job, flag) = state.next().unwrap();
        let outcome = job.run(
            &flag,
            |track, _| {
                if track.version.is_empty() {
                    Err("сеть".into())
                } else {
                    Ok(PathBuf::new())
                }
            },
            |_, _, _| {},
        );
        assert!(!state.complete(outcome));
        assert_eq!(state.pending(), 1);
        let (job, flag) = state.next().unwrap();
        assert_eq!(state.add(batch(1, 1)), 1);
        assert_eq!((state.saved, state.failed, state.total), (1, 0, 3));
        assert!(!state.complete(job.run(&flag, |_, _| Ok(PathBuf::new()), |_, _, _| {})));
        let (job, flag) = state.next().unwrap();
        let outcome = job.run(&flag, |_, _| Ok(PathBuf::new()), |_, _, _| {});
        assert!(!state.complete(outcome));
        assert_eq!(state.summary(false), "Сохранено 3 из 3");
        assert!(!state.resume());
    }

    #[test]
    fn progress_reports_the_current_file_even_when_the_previous_one_was_instant() {
        let mut state = State::default();
        state.add(batch(1, 3));
        let (job, flag) = state.next().unwrap();
        let mut started = Vec::new();
        let outcome = job.run(
            &flag,
            |_, _| Ok(PathBuf::new()),
            |i, fraction, title| {
                *flag.progress.lock().unwrap() = (i, fraction);
                started.push(title.to_owned());
            },
        );
        assert_eq!(started, ["Трек 1", "Трек 2", "Трек 3"]);
        let (title, fraction) = state.progress().unwrap();
        assert_eq!(title.as_str(), "3 из 3 · Трек 3");
        assert!((fraction - 2.0 / 3.0).abs() < 0.001);
        assert!(state.progress().is_none());
        assert_eq!(state.add(batch(4, 4)), 1);
        assert_eq!(state.progress().unwrap().1, 0.5);
        assert!(!state.complete(outcome));
        assert!(state.progress().is_none());
    }

    #[test]
    fn small_pending_tail_releases_the_completed_collection() {
        let source: Arc<[Track]> = (1..=1024).map(task).collect();
        let held = Arc::downgrade(&source);
        let mut job = batch(1, 1);
        job.tracks = source.into();
        let mut state = State::default();
        state.add(job);
        let (job, flag) = state.next().unwrap();
        let outcome = job.run(
            &flag,
            |track, p| match track.id.as_str() {
                "9" => Err("Connection reset".into()),
                "1023" => {
                    state.stop();
                    p.check()?;
                    unreachable!()
                }
                _ => Ok(PathBuf::new()),
            },
            |_, _, _| {},
        );
        drop(job);
        assert!(state.complete(outcome));
        assert_eq!(state.pending(), 3);
        assert!(held.upgrade().is_none());
        assert!(state.resume());
        let mut saved = Vec::new();
        while let Some((job, flag)) = state.next() {
            let outcome = job.run(
                &flag,
                |track, _| {
                    saved.push(track.id.clone());
                    Ok(PathBuf::new())
                },
                |_, _, _| {},
            );
            assert!(!state.complete(outcome));
        }
        assert_eq!(saved, ["9", "1023", "1024"]);
    }

    #[test]
    fn repeated_retry_uses_the_indices_of_each_previous_selection() {
        let mut state = State::default();
        state.add(batch(1, 2048));
        for divisor in [2, 4, 8, 24] {
            let (job, flag) = state.next().unwrap();
            let outcome = job.run(
                &flag,
                |track, _| {
                    if track.id.parse::<u32>().unwrap().is_multiple_of(divisor) {
                        Err("HTTP 403".into())
                    } else {
                        Ok(PathBuf::new())
                    }
                },
                |_, _, _| {},
            );
            assert!(!state.complete(outcome));
            assert_eq!(state.pending(), 2048 / divisor as usize);
            assert!(state.resume());
        }
        let (job, flag) = state.next().unwrap();
        let mut ids = Vec::new();
        let outcome = job.run(
            &flag,
            |track, _| {
                ids.push(track.id.parse::<u32>().unwrap());
                Ok(PathBuf::new())
            },
            |_, _, _| {},
        );
        assert!(!state.complete(outcome));
        assert_eq!(ids, (24..=2048).step_by(24).collect::<Vec<_>>());
        assert!(!state.resume());
    }

    #[test]
    fn stopped_transfer_retries_only_unsaved_files_in_order() {
        let mut state = State::default();
        state.add(batch(1, 5));
        let (job, flag) = state.next().unwrap();
        state.add(batch(6, 8));
        assert!(state.next().is_none());
        let outcome = job.run(
            &flag,
            |track, p| match track.id.as_str() {
                "2" => Err("Connection reset".into()),
                "4" => {
                    state.stop();
                    p.check()?;
                    unreachable!()
                }
                _ => Ok(PathBuf::new()),
            },
            |_, _, _| {},
        );
        assert!(state.complete(outcome));
        assert_eq!((state.saved, state.failed, state.total), (2, 1, 8));
        assert!(!state.owns(&flag));
        assert!(state.resume());
        let mut ids = Vec::new();
        while let Some((job, flag)) = state.next() {
            let outcome = job.run(
                &flag,
                |t, _| {
                    ids.push(t.id.clone());
                    Ok(PathBuf::new())
                },
                |_, _, _| {},
            );
            assert!(!state.complete(outcome));
        }
        assert_eq!(ids, ["2", "4", "5", "6", "7", "8"]);
        assert_eq!(state.saved, 6);
        assert!(state.retry.is_empty());
        assert!(!state.running());
        assert!(!state.resume());
    }

    #[test]
    fn cancellation_returns_the_remaining_queue_before_a_lookup_finishes() {
        let mut state = State::default();
        state.add(batch(1, 6));
        let (job, flag) = state.next().unwrap();
        state.add(batch(7, 9));
        let (ready, waiting) = std::sync::mpsc::channel();
        let (release, stalled) = std::sync::mpsc::channel();
        let worker = flag.clone();
        let thread = std::thread::spawn(move || {
            job.run(
                &worker,
                |t, p| match t.id.as_str() {
                    "2" => Err("HTTP 403".into()),
                    "5" => {
                        ready.send(()).unwrap();
                        let _ = stalled.recv_timeout(Duration::from_secs(3));
                        p.check().map(|_| PathBuf::new())
                    }
                    _ => Ok(PathBuf::new()),
                },
                |_, _, _| {},
            )
        });
        waiting.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(state.take_changes());
        assert!(!state.take_changes());
        let interrupted = state.interrupt().unwrap();
        assert!(state.complete(interrupted));
        assert_eq!((state.saved, state.failed, state.total), (3, 1, 9));
        assert!(flag.cancelled());
        assert!(!state.running());
        assert!(!state.owns(&flag));
        state.add(batch(10, 10));
        let (job, new_flag) = state.next().unwrap();
        release.send(()).unwrap();
        let late = thread.join().unwrap();
        assert_eq!(late.saved, 3);
        assert!(state.owns(&new_flag));
        assert!(!state.owns(&flag));
        assert!(!state.complete(job.run(&new_flag, |_, _| Ok(PathBuf::new()), |_, _, _| {})));
        assert_eq!(state.summary(false), "Сохранено 1 из 1 · В ожидании 6");
        assert!(state.resume());
        let mut ids = Vec::new();
        while let Some((job, flag)) = state.next() {
            let outcome = job.run(
                &flag,
                |t, _| {
                    ids.push(t.id.clone());
                    Ok(PathBuf::new())
                },
                |_, _, _| {},
            );
            assert!(!state.complete(outcome));
        }
        assert_eq!(ids, ["2", "5", "6", "7", "8", "9"]);
        assert_eq!(state.summary(false), "Сохранено 6 из 6");
        assert!(!state.resume());
    }

    #[test]
    fn cancelling_queued_work_before_it_starts_keeps_the_whole_selection() {
        let mut state = State::default();
        state.add(batch(15, 16));
        let (old_job, old_flag) = state.next().unwrap();
        let outcome = state.interrupt().unwrap();
        assert!(state.complete(outcome));
        assert!(state.resume());
        let (new_job, new_flag) = state.next().unwrap();
        assert_eq!(new_job.len(), 2);
        old_job.run(
            &old_flag,
            |_, _| panic!("cancelled job started"),
            |_, _, _| {},
        );
        assert!(state.owns(&new_flag));
        assert!(!state.owns(&old_flag));
        let outcome = new_job.run(&new_flag, |_, _| Ok(PathBuf::new()), |_, _, _| {});
        assert!(!state.complete(outcome));
        assert_eq!(state.summary(false), "Сохранено 2 из 2");
    }

    #[test]
    fn signout_invalidates_inflight_transfers_and_clears_retry() {
        let mut state = State::default();
        state.add(batch(1, 10));
        let (_, flag) = state.next().unwrap();
        state.add(batch(11, 15));
        state.reset();
        assert!(flag.cancelled());
        assert!(!state.owns(&flag));
        assert!(!state.resume());
        assert!(state.next().is_none());
        assert_eq!(state.total, 0);
    }

    #[test]
    fn failed_cancelled_and_mislabeled_responses_leave_no_files() {
        let dir = tempfile::tempdir().unwrap();
        let track = task(1);
        let dest = Destination {
            dir: dir.path(),
            track: &track,
            stem: track_file_stem(&track),
        };
        let bytes = sample_mp3();
        let size = bytes.len() as u64;
        for data in [
            b"".as_slice(),
            b"<html>not an audio stream</html>",
            b"ID3\0\0\0\0\0\0\0garbage",
            b"fLaCgarbagegarbagegarbage",
        ] {
            assert!(dest
                .write(
                    data,
                    Some(data.len() as u64),
                    Origin::Stream,
                    &mut Progress {
                        stop: &CONTINUE,
                        report: &mut |_| {}
                    }
                )
                .is_err());
        }
        assert!(matches!(
            dest.write(
                bytes.as_slice(),
                Some(size + 1),
                Origin::Stream,
                &mut Progress {
                    stop: &CONTINUE,
                    report: &mut |_| {}
                }
            ),
            Err(Failure::Interrupted(_))
        ));
        let stop = Ticket::default();
        let mut progress = Progress {
            stop: &stop,
            report: &mut |_| stop.cancel(),
        };
        assert!(dest
            .write(bytes.as_slice(), Some(size), Origin::Stream, &mut progress)
            .is_err());
        assert!(stop.cancelled());
        let incomplete = Buf::interrupted(bytes);
        assert!(dest
            .save_buffer(
                &incomplete,
                &mut Progress {
                    stop: &CONTINUE,
                    report: &mut |_| {}
                }
            )
            .is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn incomplete_payloads_are_neither_published_nor_reused() {
        let dir = tempfile::tempdir().unwrap();
        let track = task(1);
        let dest = Destination {
            dir: dir.path(),
            track: &track,
            stem: track_file_stem(&track),
        };
        let status = Ticket::default();
        for (ext, mut data) in [
            ("mp3", sample_mp3()),
            ("flac", crate::audio_decoder::test_flac32().to_vec()),
            ("aac", crate::audio_decoder::test_aac()),
        ] {
            data.pop().unwrap();
            assert!(Decoder::new(std::io::Cursor::new(data.clone())).is_ok());
            let mut progress = Progress {
                stop: &status,
                report: &mut |_| {},
            };
            assert!(dest
                .write(data.as_slice(), None, Origin::Playback, &mut progress)
                .is_err());
            assert_eq!(dir.path().read_dir().unwrap().count(), 0);
            let path = dir.path().join(format!("{}.{ext}", dest.stem));
            std::fs::write(&path, &data).unwrap();
            assert!(existing_audio(dir.path(), &dest.stem, false).is_none());
            assert_eq!(std::fs::read(&path).unwrap(), data);
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn id3_does_not_change_the_format_of_a_saved_recording() {
        let dir = tempfile::tempdir().unwrap();
        let track = task(2);
        let dest = Destination {
            dir: dir.path(),
            track: &track,
            stem: track_file_stem(&track),
        };
        let mut data = crate::tags::id3(&crate::tags::Tags {
            title: "Тон",
            artist: "Группа",
            album: "",
            track: None,
            year: None,
            cover: None,
        });
        data.extend(crate::audio_decoder::test_aac());
        let status = Ticket::default();
        let path = dest
            .write(
                data.as_slice(),
                Some(data.len() as u64),
                Origin::Playback,
                &mut Progress {
                    stop: &status,
                    report: &mut |_| {},
                },
            )
            .unwrap();
        assert_eq!(path.extension().unwrap(), "aac");
        assert_eq!(std::fs::read(&path).unwrap(), data);
        assert_eq!(existing_audio(dir.path(), &dest.stem, false), Some(path));
    }

    #[test]
    fn completed_audio_is_atomic_tagged_and_never_overwrites_an_unrelated_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = task(1);
        t.version = "Live".into();
        let raw = sample_mp3();
        let dest = Destination {
            dir: dir.path(),
            track: &t,
            stem: track_file_stem(&t),
        };
        let path = dir.path().join(format!("{}.mp3", dest.stem));
        std::fs::write(&path, b"private").unwrap();
        assert!(dest
            .write(
                raw.as_slice(),
                None,
                Origin::Stream,
                &mut Progress {
                    stop: &CONTINUE,
                    report: &mut |_| {}
                }
            )
            .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"private");
        std::fs::remove_file(&path).unwrap();
        let status = Ticket::default();
        let mut ticks = Vec::new();
        let result = dest
            .write(
                raw.as_slice(),
                Some(raw.len() as u64),
                Origin::Stream,
                &mut Progress {
                    stop: &status,
                    report: &mut |p| ticks.push(p),
                },
            )
            .unwrap();
        assert_eq!(result, path);
        assert_eq!(ticks.last(), Some(&1.0));
        assert!(ticks.windows(2).all(|p| p[0] <= p[1]));
        let tagged = std::fs::read(&result).unwrap();
        let skip = crate::tags::existing_id3_len(&tagged);
        assert!(skip > 0);
        assert_eq!(&tagged[skip..], &raw);
        let catalog = crate::downloads::Catalog::scan(
            dir.path().into(),
            &Default::default(),
            status.load.cancellation_flag(),
            |_, _| {},
        )
        .unwrap();
        assert_eq!(catalog.tracks[0].title, "Трек 1 (Live)");
        assert_eq!(catalog.tracks[0].artists, "Артист");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
    #[test]
    fn lossy_stream_does_not_override_lossless_download() {
        let buf = crate::stream::Buf::completed_bytes(b"ID3_sample_bytes_123".to_vec());
        assert!(!reusable_audio(&buf, true, false));
        assert!(reusable_audio(&buf, true, true));
        assert!(reusable_audio(&buf, false, false));
    }

    #[test]
    fn newly_downloaded_names_remain_visible_to_the_library() {
        let dir = tempfile::tempdir().unwrap();
        let hidden = ".первый сеанс";
        let folder = dir.path().join(file_name(hidden));
        std::fs::create_dir(&folder).unwrap();
        let mut track = task(8);
        track.artists = ".группа".into();
        let path = folder.join(format!("{}.mp3", track_file_stem(&track)));
        std::fs::write(&path, sample_mp3()).unwrap();
        let lib = crate::downloads::Catalog::scan(
            dir.path().into(),
            &Default::default(),
            &AtomicBool::new(false),
            |_, _| {},
        )
        .unwrap();
        assert_eq!(lib.tracks.len(), 1);
        assert_eq!(lib.tracks[0].local.as_deref(), Some(&path));
        for reserved in ["CON", "aux.list", "lpt3.", "CoM¹", "LPT².mp3", "com³"] {
            assert!(file_name(reserved).starts_with('_'), "{reserved}");
        }
        for ordinary in ["Comfort", "LPT band", "Conway", "A.B", "COM12"] {
            assert_eq!(file_name(ordinary), ordinary);
        }
        assert!(!file_name(" ... ").is_empty());
    }

    #[test]
    fn downloads_distinguish_versions_ids_and_quality() {
        let dir = tempfile::tempdir().unwrap();
        let mut track =
            crate::api::parse_track(&serde_json::json!({"id":4,"title":"Песня"})).unwrap();
        let name = track_file_stem(&track);
        std::fs::write(dir.path().join(format!("{name}.mp3")), sample_mp3()).unwrap();
        assert!(existing_audio(dir.path(), &name, false).is_some());
        assert!(existing_audio(dir.path(), &name, true).is_none());
        track.version = "Live".into();
        assert_ne!(name, track_file_stem(&track));
        track.title = "🎵".repeat(150);
        let first = track_file_stem(&track);
        assert!(first.len() + " (без цензуры).flac".len() <= 255);
        track.id = "5".into();
        assert_ne!(first, track_file_stem(&track));
    }

    #[test]
    fn download_uses_the_playing_bytes_without_resolving_the_track_again() {
        let dir = tempfile::tempdir().unwrap();
        let track =
            crate::api::parse_track(&serde_json::json!({"id":142464338,"title":"test"})).unwrap();
        let bytes = crate::audio_decoder::test_flac();
        for replacement in [false, true] {
            let mut buf = crate::stream::Buf::completed_bytes(bytes.to_vec());
            Arc::get_mut(&mut buf).unwrap().replacement = replacement;
            let path = save_track(
                &Api::new(""),
                dir.path(),
                &track,
                true,
                Some(buf),
                true,
                &mut Progress {
                    stop: &CONTINUE,
                    report: &mut |_| {},
                },
            )
            .unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            assert_eq!(
                path.to_string_lossy().contains("(без цензуры)"),
                replacement
            );
            assert_eq!(path.extension().unwrap(), "flac");
        }
    }

    #[test]
    #[ignore = "downloads one public catalog recording"]
    fn saved_catalog_audio_matches_the_complete_playback_stream() {
        use sha2::{Digest, Sha256};
        let (buf, _decoder) =
            crate::anticensor::replacement_audio("25168291", Duration::from_secs(8)).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let track =
            crate::api::parse_track(&serde_json::json!({"id":25168291,"title":"audio"})).unwrap();
        let path = save_track(
            &Api::new(""),
            dir.path(),
            &track,
            false,
            Some(buf.clone()),
            true,
            &mut Progress {
                stop: &CONTINUE,
                report: &mut |_| {},
            },
        )
        .unwrap();
        let mut played = Sha256::new();
        let size = std::io::copy(&mut buf.reader(), &mut played).unwrap();
        let mut saved = Sha256::new();
        assert_eq!(
            std::io::copy(&mut std::fs::File::open(path).unwrap(), &mut saved).unwrap(),
            size
        );
        assert!(size > 65536 && buf.complete());
        assert_eq!(saved.finalize(), played.finalize());
    }
}
