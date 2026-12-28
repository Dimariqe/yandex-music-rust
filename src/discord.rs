//! Discord Rich Presence через локальный IPC Discord (named pipe на Windows, unix-сокет на Linux) — без сторонних библиотек.
//! Показывает «Слушает …»: трек, исполнитель, обложка, полоска прогресса, кнопка на трек.

use crate::api::Track;
use crate::config::log;
use crate::player::{Player, Status};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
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

pub struct Discord {
    pub cfg: Mutex<DiscordCfg>,
    pub status: Mutex<String>,
}

#[cfg(windows)]
type Pipe = std::fs::File;
#[cfg(unix)]
type Pipe = std::os::unix::net::UnixStream;

struct Conn {
    pipe: Pipe,
    nonce: u64,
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
    fn connect(app_id: &str) -> Result<Conn, String> {
        Self::connect_using(app_id, open_pipe)
    }

    fn connect_using(
        app_id: &str,
        mut open: impl FnMut(u32) -> Option<Pipe>,
    ) -> Result<Self, String> {
        let mut last = "Откройте Discord, чтобы показать трек в профиле".to_string();
        for i in 0..10 {
            let Some(pipe) = open(i) else { continue };
            match Self::handshake(pipe, app_id) {
                Ok(conn) => return Ok(conn),
                Err(error) => last = error,
            }
        }
        Err(last)
    }

    fn handshake(pipe: Pipe, app_id: &str) -> Result<Self, String> {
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
        let mut conn = Self { pipe, nonce: 0 };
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
    shown: Option<(String, i64)>,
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
        if self
            .shown
            .as_ref()
            .is_some_and(|(id, at)| id == &track.id && at.abs_diff(start) <= 3000)
        {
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
        self.shown = Some((track.id.clone(), start));
        Ok(Some("Статус отправлен в Discord"))
    }
}

impl Discord {
    pub fn spawn(player: Player, cfg: DiscordCfg) -> Arc<Discord> {
        let d = Arc::new(Discord {
            cfg: Mutex::new(cfg),
            status: Mutex::new(String::new()),
        });
        let me = d.clone();
        thread::Builder::new()
            .name("discord".into())
            .spawn(move || me.run(player))
            .expect("discord thread");
        d
    }

    fn set_status(&self, s: impl Into<String>) {
        *self.status.lock().unwrap() = s.into();
    }

    pub fn status(&self) -> String {
        self.status.lock().unwrap().clone()
    }

    fn run(&self, player: Player) {
        let mut conn = None;
        let mut conn_app = String::new();
        let mut next_try = Instant::now();
        loop {
            thread::sleep(Duration::from_secs(1));
            let cfg = self.cfg.lock().unwrap().clone();
            let app = match cfg.app_id.trim() {
                "" => APP_ID,
                own => own,
            };
            if !cfg.enabled || app != conn_app {
                conn = None;
                conn_app = app.to_owned();
                next_try = Instant::now();
            }
            if !cfg.enabled {
                self.set_status("Выключено");
                continue;
            }
            if conn.is_none() {
                if Instant::now() < next_try {
                    continue;
                }
                match Conn::connect(app) {
                    Ok(c) => {
                        conn = Some(Presence::new(c));
                        self.set_status("Включите трек, чтобы он появился в профиле");
                    }
                    Err(e) => {
                        self.set_status(e);
                        next_try = Instant::now() + Duration::from_secs(15);
                        continue;
                    }
                }
            }
            let Some(c) = conn.as_mut() else { continue };
            let s = player.state();
            let want = s
                .track
                .as_ref()
                .filter(|track| {
                    s.status == Status::Ready && s.playing && !s.loading && track.local.is_none()
                })
                .map(|track| {
                    let start = now_ms() - (s.position * 1000.0) as i64;
                    let end = (s.duration > 1.0).then(|| start + (s.duration * 1000.0) as i64);
                    (track, start, end)
                });
            match c.update(want) {
                Ok(Some(status)) => self.set_status(status),
                Ok(None) => {}
                Err(error) => {
                    log(format!("discord: {error}"));
                    conn = None;
                    self.set_status("Связь с Discord потеряна, переподключение…");
                    next_try = Instant::now() + Duration::from_secs(5);
                }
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

    #[cfg(unix)]
    #[test]
    fn activity_retries_after_rejection_restores_after_reconnect_and_clears_on_pause() {
        let track = crate::api::parse_track(&json!({
            "id":"42","title":"Test track","artists":[{"id":"8","name":"Test artist"}]
        }))
        .unwrap();
        let want = Some((&track, 1000, Some(9000)));
        for reject in [true, false] {
            let (client, mut server) = Pipe::pair().unwrap();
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

    #[cfg(unix)]
    fn frame(op: u32, body: &[u8]) -> Vec<u8> {
        [
            op.to_le_bytes().as_slice(),
            &(body.len() as u32).to_le_bytes(),
            body,
        ]
        .concat()
    }

    #[cfg(unix)]
    fn receive(pipe: &mut Pipe, expected: u32) -> Vec<u8> {
        pipe.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut header = [0; 8];
        pipe.read_exact(&mut header).unwrap();
        assert_eq!(
            u32::from_le_bytes(header[..4].try_into().unwrap()),
            expected
        );
        let mut payload = vec![0; u32::from_le_bytes(header[4..].try_into().unwrap()) as usize];
        pipe.read_exact(&mut payload).unwrap();
        payload
    }

    #[cfg(unix)]
    #[test]
    fn delayed_handshake_and_activity_handle_fragmentation_ping_and_unrelated_events() {
        let (client, mut server) = Pipe::pair().unwrap();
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

    #[cfg(unix)]
    #[test]
    fn bad_first_socket_does_not_block_ready_peer_and_idle_pings() {
        let (stale, closed) = Pipe::pair().unwrap();
        drop(closed);
        let (good, mut server) = Pipe::pair().unwrap();
        server.write_all(&frame(1, br#"{"evt":"READY"}"#)).unwrap();
        let mut sockets = [stale, good].into_iter();
        let mut conn = Conn::connect_using(APP_ID, |_| sockets.next()).unwrap();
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

    #[cfg(unix)]
    #[test]
    fn rejects_oversized_or_invalid_frames_and_bounds_partial_reads() {
        for bad in [vec![1, 0, 0, 0, 1, 0, 16, 0], frame(1, b"{"), vec![1, 0]] {
            let (client, mut server) = Pipe::pair().unwrap();
            client.set_nonblocking(true).unwrap();
            let mut conn = Conn {
                pipe: client,
                nonce: 0,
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
