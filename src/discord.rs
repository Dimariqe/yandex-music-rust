//! Discord Rich Presence через локальный IPC Discord (named pipe на Windows, unix-сокет на Linux) — без сторонних библиотек.
//! Показывает «Слушает …»: трек, исполнитель, обложка, полоска прогресса, кнопка на трек.

use crate::api::Track;
use crate::config::log;
use crate::player::{Player, Shared, Status};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Приложение Discord, под которым все пользователи показывают статус «Слушает».
/// Его имя видно в профиле («Слушает …»), картинка `logo` — значок в углу обложки.
pub const APP_ID: &str = "1570815647133474856";
/// Ссылка второй кнопки статуса.
const PROJECT_URL: &str = env!("CARGO_PKG_REPOSITORY");

#[derive(Clone, Default)]
pub struct DiscordCfg {
    pub enabled: bool,
    /// Своё приложение вместо общего (для сборок-форков); пусто — `APP_ID`.
    pub app_id: String,
}

#[derive(Default)]
pub struct Discord {
    control: Arc<Control>,
}

#[derive(Default)]
struct Control {
    state: Mutex<ConnectionState>,
    wake: Condvar,
}

#[derive(Default)]
struct ConnectionState {
    session: Option<Arc<AtomicBool>>,
    status: String,
    closed: bool,
}

#[cfg(windows)]
type Pipe = std::fs::File;
#[cfg(unix)]
type Pipe = std::os::unix::net::UnixStream;

struct Conn {
    pipe: Pipe,
    nonce: u64,
    stop: Arc<AtomicBool>,
}

#[cfg(windows)]
fn open_pipe(i: u32) -> Option<Pipe> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(format!(r"\\.\pipe\discord-ipc-{i}"))
        .ok()
}

/// Сокет лежит в XDG_RUNTIME_DIR, у Flatpak и Snap — в своих подпапках.
#[cfg(unix)]
fn open_pipe(i: u32) -> Option<Pipe> {
    let dirs = ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(std::path::PathBuf::from);
    dirs.chain([std::path::PathBuf::from("/tmp")])
        .flat_map(|d| {
            ["", "app/com.discordapp.Discord", "snap.discord"]
                .map(|sub| d.join(sub).join(format!("discord-ipc-{i}")))
        })
        .find_map(|p| Pipe::connect(p).ok())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

const TIMEOUT: Duration = Duration::from_secs(4);

#[cfg(windows)]
fn read_available(
    pipe: &mut (impl Read + std::os::windows::io::AsRawHandle),
    dst: &mut [u8],
) -> std::io::Result<usize> {
    use std::ptr::null_mut;
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;

    let mut available = 0;
    let ok = unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut available,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    if available == 0 {
        return Err(std::io::ErrorKind::WouldBlock.into());
    }
    let limit = dst.len().min(available as usize);
    pipe.read(&mut dst[..limit])
}

#[cfg(unix)]
fn read_available(pipe: &mut Pipe, dst: &mut [u8]) -> std::io::Result<usize> {
    pipe.read(dst)
}

impl Conn {
    #[cfg(test)]
    fn connect(app_id: &str) -> Result<Conn, String> {
        Self::connect_using(app_id, open_pipe, &Default::default())
    }

    fn connect_using(
        app_id: &str,
        mut open: impl FnMut(u32) -> Option<Pipe>,
        stop: &Arc<AtomicBool>,
    ) -> Result<Self, String> {
        let mut last = "Откройте Discord, чтобы показать трек в профиле".to_string();
        for i in 0..10 {
            if stop.load(Ordering::Acquire) {
                break;
            }
            let Some(pipe) = open(i) else { continue };
            match Self::handshake_with(pipe, app_id, stop.clone()) {
                Ok(conn) => return Ok(conn),
                Err(error) => last = error,
            }
        }
        Err(last)
    }

    #[cfg(test)]
    fn handshake(pipe: Pipe, app_id: &str) -> Result<Self, String> {
        Self::handshake_with(pipe, app_id, Default::default())
    }

    fn handshake_with(pipe: Pipe, app_id: &str, stop: Arc<AtomicBool>) -> Result<Self, String> {
        #[cfg(unix)]
        pipe.set_nonblocking(true).map_err(|e| e.to_string())?;
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::System::Pipes::{SetNamedPipeHandleState, PIPE_NOWAIT};
            if unsafe {
                SetNamedPipeHandleState(
                    pipe.as_raw_handle(),
                    &PIPE_NOWAIT,
                    std::ptr::null(),
                    std::ptr::null(),
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error().to_string());
            }
        }
        let mut conn = Self {
            pipe,
            nonce: 0,
            stop,
        };
        conn.send(0, &json!({ "v": 1, "client_id": app_id }))?;
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let v = conn
                .next_frame(deadline, false)?
                .ok_or("Discord не отвечает")?;
            match v["evt"].as_str() {
                Some("READY") => return Ok(conn),
                Some("ERROR") => return Err(Self::failure(&v["data"])),
                _ => {}
            }
        }
    }

    fn failure(v: &Value) -> String {
        let msg = v["message"].as_str().unwrap_or_default();
        if v["code"].as_i64() == Some(4000) || msg.to_ascii_lowercase().contains("client id") {
            "Discord не принял Application ID".into()
        } else if msg.is_empty() {
            "Discord закрыл соединение".into()
        } else {
            format!("Discord ответил: {msg}")
        }
    }

    fn send(&mut self, op: u32, v: &Value) -> Result<(), String> {
        self.send_bytes(op, &serde_json::to_vec(v).map_err(|e| e.to_string())?)
    }

    fn send_bytes(&mut self, op: u32, body: &[u8]) -> Result<(), String> {
        let mut buf = Vec::with_capacity(8 + body.len());
        buf.extend_from_slice(&op.to_le_bytes());
        buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
        buf.extend_from_slice(body);
        let deadline = Instant::now() + TIMEOUT;
        let mut pending = buf.as_slice();
        while !pending.is_empty() {
            if self.stop.load(Ordering::Acquire) {
                return Err("Выключено".into());
            }
            if Instant::now() >= deadline {
                return Err("Discord не отвечает".into());
            }
            match self.pipe.write(pending) {
                Ok(0) => return Err("Discord отключился".into()),
                Ok(n) => pending = &pending[n..],
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10))
                }
                Err(e) => return Err(format!("запись в Discord: {e}")),
            }
        }
        Ok(())
    }

    fn read_until(
        &mut self,
        mut dst: &mut [u8],
        deadline: Instant,
        mut idle: bool,
    ) -> Result<bool, String> {
        while !dst.is_empty() {
            if self.stop.load(Ordering::Acquire) {
                return Err("Выключено".into());
            }
            if Instant::now() >= deadline {
                return Err("Discord не отвечает".into());
            }
            match read_available(&mut self.pipe, dst) {
                Ok(0) => return Err("Discord отключился".into()),
                Ok(n) => {
                    dst = &mut dst[n..];
                    idle = false;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if idle {
                        return Ok(false);
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(true)
    }

    fn next_frame(&mut self, deadline: Instant, idle: bool) -> Result<Option<Value>, String> {
        loop {
            let mut h = [0u8; 8];
            if !self.read_until(&mut h, deadline, idle)? {
                return Ok(None);
            }
            let op = u32::from_le_bytes(h[..4].try_into().unwrap());
            let len = u32::from_le_bytes(h[4..].try_into().unwrap()) as usize;
            if len > 1 << 20 {
                return Err("Слишком большой ответ Discord".into());
            }
            let mut body = vec![0; len];
            self.read_until(&mut body, deadline, false)?;
            match op {
                1 => {
                    return serde_json::from_slice(&body)
                        .map(Some)
                        .map_err(|e| e.to_string())
                }
                2 => {
                    return Err(Self::failure(
                        &serde_json::from_slice(&body).unwrap_or(Value::Null),
                    ))
                }
                3 => self.send_bytes(4, &body)?,
                4 => {}
                _ => return Err("Неизвестный ответ Discord".into()),
            }
        }
    }

    fn poll(&mut self) -> Result<(), String> {
        let deadline = Instant::now() + TIMEOUT;
        while self.next_frame(deadline, true)?.is_some() {}
        Ok(())
    }

    fn set_activity(&mut self, activity: Value) -> Result<Option<String>, String> {
        self.nonce += 1;
        let nonce = self.nonce.to_string();
        self.send(
            1,
            &json!({
                "cmd": "SET_ACTIVITY",
                "args": { "pid": std::process::id(), "activity": activity },
                "nonce": nonce,
            }),
        )?;
        let deadline = Instant::now() + TIMEOUT;
        while let Some(v) = self.next_frame(deadline, false)? {
            if v["nonce"].as_str() != Some(nonce.as_str()) {
                continue;
            }
            if v["evt"].as_str() == Some("ERROR") {
                return Ok(Some(Self::failure(&v["data"])));
            }
            return Ok(None);
        }
        Err("Discord не отвечает".into())
    }
}

fn fit(s: &str, fallback: &str) -> String {
    let s = s.trim();
    let s = if s.chars().count() < 2 { fallback } else { s };
    s.chars().take(128).collect()
}

fn activity(t: &Track, start: i64, end: Option<i64>, with_display_type: bool) -> Value {
    let url = match &t.album_id {
        Some(a) => format!("https://music.yandex.ru/album/{a}/track/{}", t.id),
        None => format!("https://music.yandex.ru/track/{}", t.id),
    };
    let mut a = json!({
        "type": 2, // «Слушает»
        "name": env!("APP_NAME"),
        "details": fit(&t.title, "Без названия"),
        "details_url": url,
        "state": fit(&t.artists, "Моя волна"),
        "timestamps": { "start": start },
        "buttons": [
            { "label": "Слушать в Яндекс Музыке", "url": url },
            { "label": "GitHub", "url": PROJECT_URL },
        ],
    });
    if let Some(end) = end {
        a["timestamps"]["end"] = json!(end);
    }
    if with_display_type {
        // В списке участников: «Слушает <название трека>», а не имя приложения.
        a["status_display_type"] = json!(2);
    }
    let album = if t.album_title.is_empty() {
        env!("APP_NAME").to_string()
    } else {
        fit(&t.album_title, env!("APP_NAME"))
    };
    a["assets"] = json!({
        "large_image": t.cover_url(400).unwrap_or_else(|| "logo".into()),
        "large_text": album,
        "small_image": "logo",
        "small_text": env!("APP_NAME"),
    });
    a
}

struct Presence {
    client: Conn,
    shown: Option<(String, i64, Option<i64>)>,
    display_type: bool,
}

impl Presence {
    fn new(client: Conn) -> Self {
        Self {
            client,
            shown: None,
            display_type: true,
        }
    }

    fn update(
        &mut self,
        want: Option<(&Track, i64, Option<i64>)>,
    ) -> Result<Option<&'static str>, String> {
        self.client.poll()?;
        let Some((track, start, end)) = want else {
            if self.shown.is_none() {
                return Ok(None);
            }
            if let Some(error) = self.client.set_activity(Value::Null)? {
                return Err(error);
            }
            self.shown = None;
            return Ok(Some("Включите трек, чтобы он появился в профиле"));
        };
        if self.shown.as_ref().is_some_and(|(id, at, until)| {
            id == &track.id
                && at.abs_diff(start) <= 3000
                && match (*until, end) {
                    (None, None) => true,
                    (Some(a), Some(b)) => a.abs_diff(b) <= 3000,
                    _ => false,
                }
        }) {
            return Ok(None);
        }
        let mut rejection =
            self.client
                .set_activity(activity(track, start, end, self.display_type))?;
        if rejection.is_some() && self.display_type {
            rejection = self
                .client
                .set_activity(activity(track, start, end, false))?;
            if rejection.is_none() {
                self.display_type = false;
            }
        }
        if let Some(error) = rejection {
            return Err(format!("Discord не принял статус: {error}"));
        }
        self.shown = Some((track.id.clone(), start, end));
        Ok(Some("Статус отправлен в Discord"))
    }
}

impl Discord {
    pub fn spawn(player: Player, cfg: DiscordCfg) -> Arc<Discord> {
        let d = Arc::new(Self::default());
        d.set_enabled(cfg.enabled);
        let control = d.control.clone();
        thread::Builder::new()
            .name("discord".into())
            .spawn(move || control.run(&cfg.app_id, || player.state(), open_pipe))
            .expect("discord thread");
        d
    }

    pub fn set_enabled(&self, enabled: bool) {
        let mut state = self.control.state.lock().unwrap();
        if enabled == state.session.is_some() {
            return;
        }
        if let Some(stop) = state.session.take() {
            stop.store(true, Ordering::Release);
        }
        state.session = enabled.then(Default::default);
        state.status = if enabled {
            String::new()
        } else {
            "Выключено".into()
        };
        self.control.wake.notify_one();
    }

    pub fn status(&self) -> String {
        self.control.state.lock().unwrap().status.clone()
    }
}

impl Drop for Discord {
    fn drop(&mut self) {
        let mut state = self.control.state.lock().unwrap();
        if let Some(stop) = state.session.take() {
            stop.store(true, Ordering::Release);
        }
        state.closed = true;
        self.control.wake.notify_one();
    }
}

fn current(s: &Shared, now: i64) -> Option<(&Track, i64, Option<i64>)> {
    let t = s.track.as_ref()?;
    if s.status != Status::Ready
        || !s.playing
        || s.loading
        || t.local.is_some()
        || !s.position.is_finite()
    {
        return None;
    }
    let speed = if s.speed.is_finite() && s.speed > 0.0 {
        s.speed
    } else {
        1.0
    };
    let ms =
        |seconds: f32| (f64::from(seconds.max(0.0)) * 1000.0 / f64::from(speed)).round() as i64;
    let start = now.saturating_sub(ms(s.position));
    let end =
        (s.duration.is_finite() && s.duration > 1.0).then(|| start.saturating_add(ms(s.duration)));
    Some((t, start, end))
}

impl Control {
    fn session(&self) -> Option<Arc<AtomicBool>> {
        let state = self.state.lock().unwrap();
        self.wake
            .wait_while(state, |s| s.session.is_none() && !s.closed)
            .unwrap()
            .session
            .clone()
    }

    fn wait(&self, stop: &AtomicBool, delay: Duration) {
        let state = self.state.lock().unwrap();
        drop(
            self.wake
                .wait_timeout_while(state, delay, |_| !stop.load(Ordering::Acquire))
                .unwrap(),
        );
    }

    fn report(&self, stop: &AtomicBool, message: impl Into<String>) {
        let mut state = self.state.lock().unwrap();
        if !stop.load(Ordering::Acquire) {
            state.status = message.into();
        }
    }

    fn run(
        &self,
        app_id: &str,
        mut snapshot: impl FnMut() -> Shared,
        mut open: impl FnMut(u32) -> Option<Pipe>,
    ) {
        let app = match app_id.trim() {
            "" => APP_ID,
            own => own,
        };
        while let Some(stop) = self.session() {
            let client = match Conn::connect_using(app, &mut open, &stop) {
                Ok(client) => client,
                Err(error) => {
                    self.report(&stop, error);
                    self.wait(&stop, Duration::from_secs(15));
                    continue;
                }
            };
            self.report(&stop, "Включите трек, чтобы он появился в профиле");
            let mut presence = Presence::new(client);
            while !stop.load(Ordering::Acquire) {
                let state = snapshot();
                match presence.update(current(&state, now_ms())) {
                    Ok(Some(status)) => self.report(&stop, status),
                    Ok(None) => {}
                    Err(error) => {
                        drop(presence);
                        if !stop.load(Ordering::Acquire) {
                            log(format!("discord: {error}"));
                            self.report(&stop, "Связь с Discord потеряна, переподключение…");
                            self.wait(&stop, Duration::from_secs(5));
                        }
                        break;
                    }
                }
                self.wait(&stop, Duration::from_secs(1));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires Discord desktop"]
    fn desktop_handshake_accepts_player_id() {
        let mut conn = Conn::connect(APP_ID).unwrap();
        conn.poll().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn empty_windows_pipe_is_pending_until_the_writer_closes() {
        let (mut reader, mut writer) = std::io::pipe().unwrap();
        let mut buf = [0; 8];
        assert_eq!(
            read_available(&mut reader, &mut buf).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        writer.write_all(b"ok").unwrap();
        assert_eq!(read_available(&mut reader, &mut buf).unwrap(), 2);
        assert_eq!(&buf[..2], b"ok");
        drop(writer);
        assert_ne!(
            read_available(&mut reader, &mut buf).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn activity_retries_after_rejection_restores_after_reconnect_and_clears_on_pause() {
        let track = crate::api::parse_track(&json!({
            "id":"42","title":"Test track","artists":[{"id":"8","name":"Test artist"}]
        }))
        .unwrap();
        let want = Some((&track, 1000, Some(9000)));
        for reject in [true, false] {
            let (client, mut server) = pipe_pair();
            let peer = thread::spawn(move || {
                receive(&mut server, 0);
                server.write_all(&frame(1, br#"{"evt":"READY"}"#)).unwrap();
                for i in 1..=2 {
                    let request: Value = serde_json::from_slice(&receive(&mut server, 1)).unwrap();
                    let activity = &request["args"]["activity"];
                    assert_eq!(activity["details"], "Test track");
                    assert_eq!(activity["state"], "Test artist");
                    assert_eq!(activity["timestamps"], json!({"start":1000,"end":9000}));
                    assert_eq!(activity.get("status_display_type").is_some(), i == 1);
                    let mut ack = json!({"nonce":request["nonce"]});
                    if i == 1 || reject {
                        ack["evt"] = json!("ERROR");
                        ack["data"] = json!({"message":"rejected"});
                    }
                    server
                        .write_all(&frame(1, ack.to_string().as_bytes()))
                        .unwrap();
                }
                if !reject {
                    let clear: Value = serde_json::from_slice(&receive(&mut server, 1)).unwrap();
                    assert_eq!(clear["args"].get("activity"), Some(&Value::Null));
                    server.write_all(&frame(1, br#"{"nonce":"3"}"#)).unwrap();
                }
            });
            let mut presence = Presence::new(Conn::handshake(client, APP_ID).unwrap());
            if reject {
                assert!(presence.update(want).unwrap_err().contains("rejected"));
                assert!(presence.shown.is_none());
            } else {
                assert!(presence.update(want).unwrap().is_some());
                assert_eq!(presence.update(want).unwrap(), None);
                assert!(presence.update(None).unwrap().is_some());
                assert!(presence.shown.is_none());
            }
            peer.join().unwrap();
        }
    }

    fn playing_track() -> Shared {
        let mut state = Shared::default();
        state.status = Status::Ready;
        state.track = crate::api::parse_track(&json!({
            "id": "42", "title": "Track", "artists": [{"name": "Artist"}]
        }));
        state.playing = true;
        state.duration = 180.0;
        state.speed = 1.0;
        state
    }

    #[test]
    fn timestamps_follow_speed_and_exclude_local_tracks_and_pending_playback() {
        let mut state = playing_track();
        for speed in [0.75, 1.0, 1.25, 1.5, 2.0] {
            state.speed = speed;
            state.position = 40.0 * speed;
            let (_, start, end) = current(&state, 50_000).unwrap();
            assert_eq!(start, 10_000);
            assert_eq!(end, Some(10_000 + (180_000.0 / speed) as i64));
            state.position += 15.0 * speed;
            let (_, next, until) = current(&state, 65_000).unwrap();
            assert_eq!((next, until), (start, end));
        }
        state.loading = true;
        assert!(current(&state, 0).is_none());
        state.loading = false;
        state.playing = false;
        assert!(current(&state, 0).is_none());
        state.playing = true;
        state.track = Some(Track::on_device(
            "music/offline.wav".into(),
            "Private".into(),
            "Artist".into(),
        ));
        assert!(current(&state, 0).is_none());
    }

    #[test]
    fn disabling_discord_interrupts_handshake_pending_ack_and_idle_wait() {
        let discord = Discord::default();
        let control = discord.control.clone();
        let (clients, mut servers): (Vec<_>, Vec<_>) =
            (0..3).map(|_| pipe_pair()).unzip();
        let mut clients = clients.into_iter();
        let worker =
            thread::spawn(move || control.run("  12345  ", playing_track, |_| clients.next()));
        for (i, server) in servers.iter_mut().enumerate() {
            discord.set_enabled(true);
            let hello: Value = serde_json::from_slice(&receive(server, 0)).unwrap();
            assert_eq!(hello["client_id"], "12345");
            if i > 0 {
                server.write_all(&frame(1, br#"{"evt":"READY"}"#)).unwrap();
                let req: Value = serde_json::from_slice(&receive(server, 1)).unwrap();
                assert_eq!(req["args"]["activity"]["details"], "Track");
                if i == 2 {
                    server.write_all(&frame(1, br#"{"nonce":"1"}"#)).unwrap();
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while discord.status() != "Статус отправлен в Discord" {
                        assert!(Instant::now() < deadline);
                        thread::sleep(Duration::from_millis(5));
                    }
                }
            }
            discord.set_enabled(false);
            assert_eq!(read_peer(server, &mut [0u8; 1], Duration::from_millis(800)).unwrap(), 0);
            assert_eq!(discord.status(), "Выключено");
        }
        drop(discord);
        worker.join().unwrap();
    }

    #[test]
    fn changing_sessions_interrupts_reconnect_backoff_without_stale_status() {
        use std::sync::mpsc;
        let discord = Discord::default();
        let control = discord.control.clone();
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            control.run("", playing_track, |index| {
                if index == 9 {
                    tx.send(()).unwrap();
                }
                None
            })
        });
        for _ in 0..5 {
            discord.set_enabled(true);
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
            discord.set_enabled(false);
            assert_eq!(discord.status(), "Выключено");
        }
        drop(discord);
        worker.join().unwrap();
    }

    #[test]
    fn known_duration_updates_existing_status_even_when_start_is_unchanged() {
        let track = crate::api::parse_track(&json!({
            "id": "42", "title": "Title", "artists": [{"name": "Artist"}]
        }))
        .unwrap();
        let (client, mut server) = pipe_pair();
        let peer = thread::spawn(move || {
            receive(&mut server, 0);
            server.write_all(&frame(1, br#"{"evt":"READY"}"#)).unwrap();
            for expected in [None, Some(65000)] {
                let request: Value = serde_json::from_slice(&receive(&mut server, 1)).unwrap();
                let times = &request["args"]["activity"]["timestamps"];
                assert_eq!(times["end"].as_i64(), expected);
                let ack = json!({"nonce":request["nonce"]});
                server
                    .write_all(&frame(1, ack.to_string().as_bytes()))
                    .unwrap();
            }
        });
        let mut presence = Presence::new(Conn::handshake(client, APP_ID).unwrap());
        assert!(presence
            .update(Some((&track, 5000, None)))
            .unwrap()
            .is_some());
        assert!(presence
            .update(Some((&track, 5250, None)))
            .unwrap()
            .is_none());
        assert!(presence
            .update(Some((&track, 5000, Some(65000))))
            .unwrap()
            .is_some());
        peer.join().unwrap();
    }

    #[cfg(unix)]
    fn pipe_pair() -> (Pipe, Pipe) {
        Pipe::pair().unwrap()
    }

    #[cfg(windows)]
    fn pipe_pair() -> (Pipe, Pipe) {
        use std::os::windows::io::FromRawHandle;
        use std::ptr::{null, null_mut};
        use std::sync::atomic::AtomicU32;
        use windows_sys::Win32::{
            Foundation::{ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE},
            Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX},
            System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS},
        };
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!(r"\\.\pipe\music-rust-test-{}-{id}", std::process::id());
        let path: Vec<_> = name.encode_utf16().chain([0]).collect();
        let handle = unsafe {
            CreateNamedPipeW(
                path.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_REJECT_REMOTE_CLIENTS,
                1,
                65536,
                65536,
                0,
                null(),
            )
        };
        assert_ne!(handle, INVALID_HANDLE_VALUE, "{}", std::io::Error::last_os_error());
        let server = unsafe { Pipe::from_raw_handle(handle) };
        let client = std::fs::OpenOptions::new().read(true).write(true).open(name).unwrap();
        if unsafe { ConnectNamedPipe(handle, null_mut()) } == 0 {
            let error = std::io::Error::last_os_error();
            assert_eq!(error.raw_os_error(), Some(ERROR_PIPE_CONNECTED as i32), "{error}");
        }
        (client, server)
    }

    fn read_peer(pipe: &mut Pipe, dst: &mut [u8], timeout: Duration) -> std::io::Result<usize> {
        #[cfg(unix)]
        pipe.set_read_timeout(Some(timeout))?;
        let deadline = Instant::now() + timeout;
        loop {
            match read_available(pipe, dst) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(2));
                }
                #[cfg(windows)]
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(0),
                result => return result,
            }
        }
    }

    fn receive_bytes(pipe: &mut Pipe, mut dst: &mut [u8]) {
        while !dst.is_empty() {
            let n = read_peer(pipe, dst, TIMEOUT).unwrap();
            assert!(n > 0);
            dst = &mut dst[n..];
        }
    }

    fn frame(op: u32, body: &[u8]) -> Vec<u8> {
        [
            op.to_le_bytes().as_slice(),
            &(body.len() as u32).to_le_bytes(),
            body,
        ]
        .concat()
    }

    fn receive(pipe: &mut Pipe, expected: u32) -> Vec<u8> {
        let mut header = [0; 8];
        receive_bytes(pipe, &mut header);
        assert_eq!(
            u32::from_le_bytes(header[..4].try_into().unwrap()),
            expected
        );
        let mut payload = vec![0; u32::from_le_bytes(header[4..].try_into().unwrap()) as usize];
        receive_bytes(pipe, &mut payload);
        payload
    }

    #[test]
    fn delayed_handshake_and_activity_handle_fragmentation_ping_and_unrelated_events() {
        let (client, mut server) = pipe_pair();
        let peer = thread::spawn(move || {
            let hello: Value = serde_json::from_slice(&receive(&mut server, 0)).unwrap();
            assert_eq!(hello, json!({"v":1, "client_id":"12345"}));
            thread::sleep(Duration::from_millis(35));
            server.write_all(&frame(3, b"first")).unwrap();
            assert_eq!(receive(&mut server, 4), b"first");
            let ready = frame(1, br#"{"evt":"READY"}"#);
            for chunk in ready.chunks(5) {
                server.write_all(chunk).unwrap();
                thread::sleep(Duration::from_millis(8));
            }
            let update: Value = serde_json::from_slice(&receive(&mut server, 1)).unwrap();
            assert_eq!(update["cmd"], "SET_ACTIVITY");
            assert_eq!(update["args"]["activity"]["details"], "test");
            server
                .write_all(&frame(1, br#"{"nonce":"other","evt":"ERROR"}"#))
                .unwrap();
            server.write_all(&frame(3, b"\x00\xff")).unwrap();
            assert_eq!(receive(&mut server, 4), b"\x00\xff");
            server
                .write_all(&frame(1, br#"{"nonce":"1","evt":null}"#))
                .unwrap();
            let clear: Value = serde_json::from_slice(&receive(&mut server, 1)).unwrap();
            assert_eq!(clear["nonce"], "2");
            assert_eq!(clear["args"].get("activity"), Some(&Value::Null));
            server.write_all(&frame(1, br#"{"nonce":"2"}"#)).unwrap();
        });
        let mut client = Conn::handshake(client, "12345").unwrap();
        assert_eq!(
            client.set_activity(json!({"details":"test"})).unwrap(),
            None
        );
        assert_eq!(client.set_activity(Value::Null).unwrap(), None);
        peer.join().unwrap();
    }

    #[test]
    fn bad_first_socket_does_not_block_ready_peer_and_idle_pings() {
        let (stale, closed) = pipe_pair();
        drop(closed);
        let (good, mut server) = pipe_pair();
        server.write_all(&frame(1, br#"{"evt":"READY"}"#)).unwrap();
        let mut sockets = [stale, good].into_iter();
        let mut conn =
            Conn::connect_using(APP_ID, |_| sockets.next(), &Default::default()).unwrap();
        receive(&mut server, 0);
        conn.poll().unwrap();
        server.write_all(&frame(3, b"heartbeat")).unwrap();
        conn.poll().unwrap();
        assert_eq!(receive(&mut server, 4), b"heartbeat");
        server.write_all(&frame(2, br#"{"code":4000}"#)).unwrap();
        assert!(conn.poll().unwrap_err().contains("Application ID"));
        drop(server);
        assert!(conn.poll().is_err());
    }

    #[test]
    fn rejects_oversized_or_invalid_frames_and_bounds_partial_reads() {
        for bad in [vec![1, 0, 0, 0, 1, 0, 16, 0], frame(1, b"{"), vec![1, 0]] {
            let (client, mut server) = pipe_pair();
            #[cfg(unix)]
            client.set_nonblocking(true).unwrap();
            let mut conn = Conn {
                pipe: client,
                nonce: 0,
                stop: Default::default(),
            };
            server.write_all(&bad).unwrap();
            let deadline = Instant::now() + Duration::from_millis(50);
            assert!(conn.next_frame(deadline, true).is_err());
        }
    }

    /// Нужен запущенный Discord: с неверным ID он должен вежливо отказать.
    #[test]
    #[ignore]
    fn handshake_rejects_bad_id() {
        let r = Conn::connect("1");
        println!("{:?}", r.as_ref().err());
        assert!(matches!(r, Err(ref e) if e.contains("Application ID")));
    }
}
