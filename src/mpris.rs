//! MPRIS на Linux: медиаклавиши, плеер в панели GNOME и KDE, playerctl. Сервер D-Bus живёт
//! в своём потоке на однопоточном исполнителе: `mpris_server::Player` не Send. Состояние,
//! как и у статуса Discord, он берёт у плеера сам, а команды отдаёт в поток интерфейса.

use crate::api::Track;
use crate::config::log;
use crate::player::{MediaClock, Player, Repeat, Shared};
use async_io::Timer;
use mpris_server::{LoopStatus, Metadata, PlaybackStatus, Player as Server, Time, TrackId};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Команда от системы. Время — в секундах.
pub enum Event {
    PlayPause,
    Play,
    Pause,
    Next,
    Prev,
    Seek { id: String, seconds: f32 },
    Speed(usize),
    Repeat(Repeat),
    Shuffle(bool),
    SeekBy(f32),
    Volume(f32),
    Raise,
    Quit,
}

/// Поднять сервер. Без сессионной шины D-Bus (WSL, голый оконный менеджер) приложение
/// просто работает без MPRIS, причина остаётся в логе.
pub fn spawn(player: Player, on_event: impl Fn(Event) + Send + 'static) {
    let started = std::thread::Builder::new().name("mpris".into()).spawn(move || {
        if let Err(e) = async_io::block_on(run(player, on_event)) {
            log(format!("MPRIS: {e}"));
        }
    });
    if let Err(e) = started {
        log(format!("MPRIS: поток не запустился: {e}"));
    }
}

async fn run(player: Player, on_event: impl Fn(Event) + 'static) -> mpris_server::zbus::Result<()> {
    let server = Server::builder("yamusic_rs")
        .identity(env!("APP_NAME"))
        .desktop_entry(env!("CARGO_PKG_NAME"))
        .can_raise(true)
        .can_quit(true)
        .can_play(true)
        .can_pause(true)
        .can_seek(false)
        .minimum_rate(0.75)
        .maximum_rate(2.0)
        .build()
        .await?;

    let on_event = Rc::new(on_event);
    let send = |e: fn() -> Event| {
        let f = on_event.clone();
        move |_: &Server| f(e())
    };
    server.connect_play_pause(send(|| Event::PlayPause));
    server.connect_play(send(|| Event::Play));
    server.connect_pause(send(|| Event::Pause));
    server.connect_stop(send(|| Event::Pause));
    server.connect_next(send(|| Event::Next));
    server.connect_previous(send(|| Event::Prev));
    server.connect_raise(send(|| Event::Raise));
    server.connect_quit(send(|| Event::Quit));
    let f = on_event.clone();
    server.connect_seek(move |_, offset| f(Event::SeekBy(secs(offset))));
    let f = on_event.clone();
    let current = player.clone();
    server.connect_set_position(move |_, id, pos| {
        if let Some(event) = seek_for(&current.state(), id, pos) {
            f(event);
        }
    });
    let f = on_event.clone();
    server.connect_set_rate(move |_, rate| {
        if rate == 0.0 {
            f(Event::Pause);
        } else if let Some(i) = crate::player::SPEEDS.iter().position(|&s| f64::from(s) == rate) {
            f(Event::Speed(i));
        }
    });
    let f = on_event.clone();
    server.connect_set_loop_status(move |_, mode| {
        let repeat = match mode {
            LoopStatus::None => Repeat::Off,
            LoopStatus::Track => Repeat::One,
            LoopStatus::Playlist => Repeat::All,
        };
        f(Event::Repeat(repeat));
    });
    let f = on_event.clone();
    server.connect_set_shuffle(move |_, on| f(Event::Shuffle(on)));
    let f = on_event;
    server.connect_set_volume(move |_, v| {
        if v.is_finite() { f(Event::Volume(v.clamp(0.0, 1.0) as f32)); }
    });

    futures_lite::future::or(server.run(), follow(&server, &player)).await;
    Ok(())
}

fn seek_for(state: &Shared, id: &TrackId, pos: Time) -> Option<Event> {
    let track = state.track.as_ref()?;
    if state.loading || &track_id(&track.id) != id || pos.as_micros() < 0
        || state.duration <= 0.0 || pos.as_micros() > time(state.duration).as_micros() {
        return None;
    }
    Some(Event::Seek { id: track.id.clone(), seconds: secs(pos) })
}

/// Раз в полсекунды переносит состояние плеера в свойства MPRIS. Сигналы об изменениях
/// сервер шлёт сам, но только когда значение действительно поменялось.
async fn follow(server: &Server, player: &Player) {
    let mut track: Option<Track> = None;
    let mut length = 0.0;
    // Где была позиция при прошлой проверке: скачок больше пары секунд — это перемотка,
    // о ней клиентам нужно сообщить сигналом Seeked.
    let mut last: Option<MediaClock> = None;
    loop {
        Timer::after(Duration::from_millis(500)).await;
        let s = player.state();
        let duration = s.media_duration();
        if !same_track(track.as_ref(), s.track.as_ref()) || length != duration {
            let metadata = s.track.as_ref().map_or_else(Metadata::new, |t| metadata(t, duration));
            let has = s.track.is_some();
            if server.set_metadata(metadata).await.is_ok()
                && server.set_can_go_next(has).await.is_ok()
                && server.set_can_go_previous(has).await.is_ok()
            {
                if track.as_ref().map(|t| &t.id) != s.track.as_ref().map(|t| &t.id) { last = None; }
                track = s.track.clone();
                length = duration;
            }
        }
        let _ = server.set_can_seek(s.track.is_some() && !s.loading && s.duration > 0.0).await;
        let _ = server.set_rate(f64::from(s.speed)).await;
        let mode = match s.repeat {
            Repeat::Off => LoopStatus::None,
            Repeat::One => LoopStatus::Track,
            Repeat::All => LoopStatus::Playlist,
        };
        let _ = server.set_loop_status(mode).await;
        let _ = server.set_shuffle(s.shuffle).await;
        let _ = server.set_playback_status(status(&s)).await;
        let _ = server.set_volume(f64::from(s.volume)).await;
        server.set_position(time(s.position));
        let clock = MediaClock::new(&s, Instant::now());
        if last.is_some_and(|previous| previous.discontinuity(&clock, 2.0)) {
            let _ = server.seeked(time(s.position)).await;
        }
        last = Some(clock);
    }
}

fn same_track(a: Option<&Track>, b: Option<&Track>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.same_media(b),
        (None, None) => true,
        _ => false,
    }
}

fn status(s: &Shared) -> PlaybackStatus {
    match (&s.track, s.playing) {
        (None, _) => PlaybackStatus::Stopped,
        (Some(_), true) => PlaybackStatus::Playing,
        (Some(_), false) => PlaybackStatus::Paused,
    }
}

fn metadata(t: &Track, duration: f32) -> Metadata {
    let title = t.media_title();
    let mut b = Metadata::builder().trackid(track_id(&t.id)).title(title).artist([t.artists.clone()]);
    if !t.album_title.is_empty() {
        b = b.album(t.album_title.clone());
    }
    if duration > 0.0 {
        b = b.length(time(duration));
    }
    if let Some(url) = t.cover_url(400) {
        b = b.art_url(url);
    }
    b.build()
}

/// Путь объекта D-Bus для трека: в нём допустимы только буквы, цифры и `_`.
fn track_id(id: &str) -> TrackId {
    use std::fmt::Write;
    let mut safe = String::with_capacity(id.len());
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() {
            safe.push(byte as char);
        } else {
            let _ = write!(safe, "_{byte:02x}");
        }
    }
    TrackId::try_from(format!("/local/music_rust/track/t{safe}")).unwrap_or(TrackId::NO_TRACK)
}

fn time(secs: f32) -> Time {
    Time::from_micros((f64::from(secs.max(0.0)) * 1_000_000.0).round() as i64)
}

fn secs(t: Time) -> f32 {
    t.as_micros() as f32 / 1_000_000.0
}

#[cfg(test)]
mod tests {
    #[test]
    fn stale_position_never_moves_the_new_track() {
        use super::{seek_for, Event, Shared, Time, Track};
        let track = Track::on_device("music.ogg".into(), "Tone".into(), String::new());
        let id = super::track_id(&track.id);
        let mut state = Shared::default();
        state.track = Some(track);
        state.duration = 23.0;
        let sec = Time::from_micros(1_000_000);
        assert!(seek_for(&state, &super::track_id("previous"), sec).is_none());
        assert!(seek_for(&state, &id, Time::from_micros(-1)).is_none());
        assert!(seek_for(&state, &id, Time::from_micros(23_000_001)).is_none());
        assert!(matches!(seek_for(&state, &id, sec), Some(Event::Seek { seconds: 1.0, .. })));
        state.loading = true;
        assert!(seek_for(&state, &id, sec).is_none());
    }

    #[test]
    fn track_id() {
        let ok = |id: &str| super::track_id(id) != mpris_server::TrackId::NO_TRACK;
        assert!(ok("12345"));
        assert!(ok("12345:678"));
        assert!(ok(""));
        let ids = ["1:23", "1_23", "1-23", "1_3a23", "1а23", "1б23"];
        for (i, id) in ids.iter().enumerate() {
            assert!(ok(id));
            for other in &ids[..i] {
                assert_ne!(super::track_id(id), super::track_id(other));
            }
        }
    }
}
