use crate::api::Track;
use crate::player::{Cmd, MediaClock, Player, Repeat, Shared, SPEEDS};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::{factory, Result, HSTRING};
use windows::Foundation::{TimeSpan, TypedEventHandler, Uri};
use windows::Media::{
    AutoRepeatModeChangeRequestedEventArgs, MediaPlaybackAutoRepeatMode as Mode,
    MediaPlaybackStatus as Status, MediaPlaybackType, PlaybackPositionChangeRequestedEventArgs,
    PlaybackRateChangeRequestedEventArgs, ShuffleEnabledChangeRequestedEventArgs,
    SystemMediaTransportControls as Transport, SystemMediaTransportControlsButton as Button,
    SystemMediaTransportControlsButtonPressedEventArgs,
    SystemMediaTransportControlsDisplayUpdater as Display,
    SystemMediaTransportControlsTimelineProperties as Timeline,
};
use windows::Storage::Streams::RandomAccessStreamReference;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::WinRT::ISystemMediaTransportControlsInterop;

fn button(player: &Player, key: Button) {
    match key {
        Button::Play => {
            let _ = slint::invoke_from_event_loop(|| crate::gui::play_from_controls(false));
        }
        Button::Pause | Button::Stop => player.send(Cmd::Pause),
        Button::Next => player.send(Cmd::Next),
        Button::Previous => player.send(Cmd::Prev),
        Button::FastForward => player.send(Cmd::SeekBy(2.0)),
        Button::Rewind => player.send(Cmd::SeekBy(-2.0)),
        _ => {}
    }
}

fn mode(repeat: Repeat) -> Mode {
    match repeat {
        Repeat::Off => Mode::None,
        Repeat::One => Mode::Track,
        Repeat::All => Mode::List,
    }
}

fn repeat(mode: Mode) -> Option<Repeat> {
    match mode {
        Mode::None => Some(Repeat::Off),
        Mode::Track => Some(Repeat::One),
        Mode::List => Some(Repeat::All),
        _ => None,
    }
}

fn time(seconds: f32) -> TimeSpan {
    TimeSpan {
        Duration: (f64::from(seconds.max(0.0)) * 10_000_000.0).round() as i64,
    }
}

fn seek(current: &Mutex<Option<String>>, pos: TimeSpan) -> Option<Cmd> {
    if pos.Duration < 0 {
        return None;
    }
    let id = current.lock().ok()?.clone()?;
    Some(Cmd::SeekTrack {
        id,
        seconds: (pos.Duration as f64 / 10_000_000.0) as f32,
    })
}

type Listener = (i64, fn(&Transport, i64) -> Result<()>);

struct Controls {
    transport: Transport,
    display: Display,
    timeline: Timeline,
    listeners: Vec<Listener>,
    current: Arc<Mutex<Option<String>>>,
    track: Option<Track>,
    clock: Option<MediaClock>,
    duration: f32,
    speed: f32,
    repeat: Repeat,
    shuffle: bool,
}

impl Controls {
    fn open(window: HWND, player: &Player) -> Result<Self> {
        let interop = factory::<Transport, ISystemMediaTransportControlsInterop>()?;
        let transport: Transport = unsafe { interop.GetForWindow(window)? };
        let mut controls = Self {
            display: transport.DisplayUpdater()?,
            timeline: Timeline::new()?,
            transport,
            listeners: Vec::new(),
            current: Arc::default(),
            track: None,
            clock: None,
            duration: 0.0,
            speed: 1.0,
            repeat: Repeat::Off,
            shuffle: false,
        };
        controls.attach(player)?;
        Ok(controls)
    }

    fn attach(&mut self, player: &Player) -> Result<()> {
        let t = &self.transport;
        t.SetIsPlayEnabled(true)?;
        t.SetIsPauseEnabled(true)?;
        t.SetIsStopEnabled(true)?;
        t.SetIsNextEnabled(true)?;
        t.SetIsPreviousEnabled(true)?;
        t.SetIsFastForwardEnabled(true)?;
        t.SetIsRewindEnabled(true)?;
        let p = player.clone();
        let press = TypedEventHandler::<
            Transport,
            SystemMediaTransportControlsButtonPressedEventArgs,
        >::new(move |_, args| {
            button(&p, args.ok()?.Button()?);
            Ok(())
        });
        self.listeners
            .push((t.ButtonPressed(&press)?, Transport::RemoveButtonPressed));

        let current = self.current.clone();
        let p = player.clone();
        let position =
            TypedEventHandler::<Transport, PlaybackPositionChangeRequestedEventArgs>::new(
                move |_, args| {
                    if let Some(cmd) = seek(&current, args.ok()?.RequestedPlaybackPosition()?) {
                        p.send(cmd);
                    }
                    Ok(())
                },
            );
        self.listeners.push((
            t.PlaybackPositionChangeRequested(&position)?,
            Transport::RemovePlaybackPositionChangeRequested,
        ));

        let p = player.clone();
        let rate = TypedEventHandler::<Transport, PlaybackRateChangeRequestedEventArgs>::new(
            move |_, args| {
                let value = args.ok()?.RequestedPlaybackRate()?;
                if let Some(&speed) = SPEEDS.iter().find(|&&s| f64::from(s) == value) {
                    p.send(Cmd::Speed(speed));
                }
                Ok(())
            },
        );
        if let Ok(token) = t.PlaybackRateChangeRequested(&rate) {
            self.listeners
                .push((token, Transport::RemovePlaybackRateChangeRequested));
        }

        let p = player.clone();
        let shuffle = TypedEventHandler::<Transport, ShuffleEnabledChangeRequestedEventArgs>::new(
            move |_, args| {
                let on = args.ok()?.RequestedShuffleEnabled()?;
                p.send(Cmd::Shuffle(on));
                Ok(())
            },
        );
        if let Ok(token) = t.ShuffleEnabledChangeRequested(&shuffle) {
            self.listeners
                .push((token, Transport::RemoveShuffleEnabledChangeRequested));
        }

        let p = player.clone();
        let looping = TypedEventHandler::<Transport, AutoRepeatModeChangeRequestedEventArgs>::new(
            move |_, args| {
                if let Some(value) = repeat(args.ok()?.RequestedAutoRepeatMode()?) {
                    p.send(Cmd::Repeat(value));
                }
                Ok(())
            },
        );
        if let Ok(token) = t.AutoRepeatModeChangeRequested(&looping) {
            self.listeners
                .push((token, Transport::RemoveAutoRepeatModeChangeRequested));
        }
        t.SetIsEnabled(true)
    }

    fn metadata(&self, track: Option<&Track>, with_cover: bool) -> Result<()> {
        self.display.ClearAll()?;
        if let Some(track) = track {
            self.display.SetType(MediaPlaybackType::Music)?;
            let info = self.display.MusicProperties()?;
            info.SetTitle(&HSTRING::from(track.media_title()))?;
            info.SetArtist(&HSTRING::from(&track.artists))?;
            info.SetAlbumTitle(&HSTRING::from(&track.album_title))?;
            if let Some(url) = track.cover_url(400).filter(|_| with_cover) {
                let uri = Uri::CreateUri(&HSTRING::from(url))?;
                let cover = RandomAccessStreamReference::CreateFromUri(&uri)?;
                self.display.SetThumbnail(&cover)?;
            }
        }
        self.display.Update()
    }

    fn update(&mut self, state: &Shared, now: Instant) -> Result<()> {
        let track = state.track.as_ref();
        let fresh = match (&self.track, track) {
            (Some(old), Some(new)) => !old.same_media(new),
            (None, None) => return Ok(()),
            _ => true,
        };
        if fresh {
            if let Ok(mut id) = self.current.lock() {
                *id = None;
            }
            self.metadata(track, true).or_else(|error| {
                if track.is_some_and(|t| t.cover.is_some()) {
                    self.metadata(track, false)
                } else {
                    Err(error)
                }
            })?;
            if let Ok(mut id) = self.current.lock() {
                *id = track.map(|t| t.id.clone());
            }
            self.track = track.cloned();
        }
        let clock = MediaClock::new(state, now);
        let duration = state.media_duration();
        let t = &self.transport;
        if fresh || state.shuffle != self.shuffle {
            let _ = t.SetShuffleEnabled(state.shuffle);
            self.shuffle = state.shuffle;
        }
        if fresh || state.repeat != self.repeat {
            let _ = t.SetAutoRepeatMode(mode(state.repeat));
            self.repeat = state.repeat;
        }
        if fresh || state.speed != self.speed {
            if SPEEDS.contains(&state.speed) {
                let _ = t.SetPlaybackRate(state.speed.into());
            }
            self.speed = state.speed;
        }
        if !fresh
            && duration == self.duration
            && self
                .clock
                .as_ref()
                .is_some_and(|last| !last.should_sync(&clock, Some(Duration::from_secs(5))))
        {
            return Ok(());
        }
        let status = if track.is_none() {
            Status::Stopped
        } else if state.playing {
            Status::Playing
        } else {
            Status::Paused
        };
        t.SetPlaybackStatus(status)?;
        if fresh || duration != self.duration {
            self.timeline.SetStartTime(time(0.0))?;
            self.timeline.SetMinSeekTime(time(0.0))?;
            self.timeline.SetEndTime(time(duration))?;
            self.timeline.SetMaxSeekTime(time(duration))?;
        }
        self.timeline
            .SetPosition(time(clock.position.min(duration)))?;
        t.UpdateTimelineProperties(&self.timeline)?;
        self.duration = duration;
        self.clock = Some(clock);
        Ok(())
    }
}

impl Drop for Controls {
    fn drop(&mut self) {
        for (token, unregister) in self.listeners.drain(..) {
            let _ = unregister(&self.transport, token);
        }
        let _ = self.transport.SetPlaybackStatus(Status::Closed);
        let _ = self.display.ClearAll().and_then(|_| self.display.Update());
        let _ = self.transport.SetIsEnabled(false);
    }
}

pub struct Session {
    player: Player,
    window: HWND,
    controls: Option<Controls>,
    retry: Option<Instant>,
    retry_keys: Option<Instant>,
}

impl Session {
    pub fn new(window: *mut std::ffi::c_void, player: &Player) -> Self {
        let mut session = Self {
            player: player.clone(),
            window: HWND(window),
            controls: None,
            retry: None,
            retry_keys: None,
        };
        session.connect();
        session
    }

    fn sync_keys(&mut self) {
        self.retry_keys = (!crate::tray::fallback_media_keys(self.controls.is_none()))
            .then(|| Instant::now() + Duration::from_secs(5));
    }

    fn fallback(&mut self, error: windows::core::Error) {
        self.controls = None;
        if self.retry.is_none() {
            crate::config::log(format!(
                "Системные медиаклавиши недоступны ({:?}). Используем управление окна",
                error.code()
            ));
        }
        self.sync_keys();
        self.retry = Some(Instant::now() + Duration::from_secs(60));
    }

    fn connect(&mut self) {
        match Controls::open(self.window, &self.player) {
            Ok(controls) => {
                self.controls = Some(controls);
                if self.retry.take().is_some() {
                    self.sync_keys();
                }
            }
            Err(error) => self.fallback(error),
        }
    }

    pub fn sync(&mut self, state: &Shared) {
        let now = Instant::now();
        if state.track.is_some() && self.retry.is_some_and(|due| now >= due) {
            self.connect();
        } else if self.retry_keys.is_some_and(|due| now >= due) {
            self.sync_keys();
        }
        if let Some(controls) = &mut self.controls {
            if let Err(error) = controls.update(state, now) {
                self.fallback(error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_commands_preserve_the_displayed_song_and_reject_negative_time() {
        let current = Mutex::new(None);
        assert!(seek(&current, time(3.0)).is_none());
        *current.lock().unwrap() = Some("42".into());
        assert!(seek(&current, TimeSpan { Duration: -1 }).is_none());
        let cmd = seek(&current, time(13.75));
        *current.lock().unwrap() = Some("43".into());
        assert!(matches!(cmd, Some(Cmd::SeekTrack { id, seconds: 13.75 }) if id == "42"));
        for value in [Repeat::Off, Repeat::All, Repeat::One] {
            assert_eq!(repeat(mode(value)), Some(value));
        }
        assert_eq!(repeat(Mode(44)), None);
    }

    #[test]
    fn windows_media_keys_control_the_same_playback_engine() {
        let (player, commands) = Player::recording();
        for key in [
            Button::Pause,
            Button::Stop,
            Button::Next,
            Button::Previous,
            Button::Rewind,
            Button::FastForward,
        ] {
            button(&player, key);
        }
        assert!(matches!(
            commands().as_slice(),
            [
                Cmd::Pause,
                Cmd::Pause,
                Cmd::Next,
                Cmd::Prev,
                Cmd::SeekBy(-2.0),
                Cmd::SeekBy(2.0)
            ]
        ));
    }
}
