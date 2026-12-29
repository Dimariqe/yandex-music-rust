use crate::api::Track;
use crate::images::{ImageTarget, Images};
use crate::player::{Cmd, MediaClock, Player, Repeat, Shared, SPEEDS};
use block2::RcBlock;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::AnyObject;
use objc2::{AnyThread, Message};
use objc2_app_kit::{NSBitmapFormat, NSBitmapImageRep, NSDeviceRGBColorSpace, NSImage};
use objc2_foundation::{NSArray, NSMutableDictionary, NSNumber, NSSize, NSString};
use objc2_media_player::{
    MPChangePlaybackPositionCommandEvent, MPChangePlaybackRateCommandEvent,
    MPChangeRepeatModeCommandEvent, MPChangeShuffleModeCommandEvent, MPMediaItemArtwork,
    MPMediaItemPropertyAlbumTitle, MPMediaItemPropertyArtist, MPMediaItemPropertyArtwork,
    MPMediaItemPropertyPlaybackDuration, MPMediaItemPropertyTitle, MPNowPlayingInfoCenter,
    MPNowPlayingInfoPropertyElapsedPlaybackTime, MPNowPlayingInfoPropertyPlaybackRate,
    MPNowPlayingPlaybackState, MPRemoteCommand, MPRemoteCommandCenter, MPRemoteCommandEvent,
    MPRemoteCommandHandlerStatus, MPRepeatType, MPShuffleType,
};
use slint::Image;
use std::cell::Cell;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

fn artwork(picture: &Image) -> Option<Retained<MPMediaItemArtwork>> {
    let pixels = picture.to_rgba8()?;
    let width = pixels.width() as usize;
    let height = pixels.height() as usize;
    if width == 0 || height == 0 || width > 400 || height > 400 {
        return None;
    }
    let stride = width * 4;
    let bitmap = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bitmapFormat_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(), std::ptr::null_mut(), width as isize, height as isize,
            8, 4, true, false, NSDeviceRGBColorSpace, NSBitmapFormat::AlphaNonpremultiplied,
            stride as isize, 32,
        )
    }?;
    let dst = NonNull::new(bitmap.bitmapData())?;
    if bitmap.bytesPerRow() != stride as isize || pixels.as_bytes().len() != stride * height {
        return None;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(pixels.as_bytes().as_ptr(), dst.as_ptr(), stride * height)
    };
    let size = NSSize::new(width as f64, height as f64);
    let image = NSImage::initWithSize(NSImage::alloc(), size);
    image.addRepresentation(&bitmap);
    let handler = RcBlock::new(move |_: NSSize| {
        let pointer = NonNull::from(&*image);
        let _ = Retained::autorelease_ptr(image.clone());
        pointer
    });
    Some(unsafe {
        MPMediaItemArtwork::initWithBoundsSize_requestHandler(
            MPMediaItemArtwork::alloc(),
            size,
            &handler,
        )
    })
}

struct Target {
    command: Retained<MPRemoteCommand>,
    token: Retained<AnyObject>,
}

impl Target {
    fn new(
        command: &MPRemoteCommand,
        f: impl Fn(&MPRemoteCommandEvent) -> bool + Send + Sync + 'static,
    ) -> Self {
        let handler = RcBlock::new(move |event: NonNull<MPRemoteCommandEvent>| {
            if f(unsafe { event.as_ref() }) {
                MPRemoteCommandHandlerStatus::Success
            } else {
                MPRemoteCommandHandlerStatus::CommandFailed
            }
        });
        let token = unsafe {
            command.setEnabled(true);
            command.addTargetWithHandler(&handler)
        };
        Self {
            command: command.retain(),
            token,
        }
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        unsafe { self.command.removeTarget(Some(&self.token)) };
    }
}

type Current = Arc<Mutex<Option<String>>>;

fn seek(current: &Current, pos: f64) -> Option<Cmd> {
    let seconds = pos as f32;
    if !seconds.is_finite() || pos < 0.0 {
        return None;
    }
    current
        .lock()
        .ok()?
        .clone()
        .map(|id| Cmd::SeekTrack { id, seconds })
}

fn repeat_command(value: MPRepeatType) -> Option<Cmd> {
    Some(Cmd::Repeat(match value {
        MPRepeatType::Off => Repeat::Off,
        MPRepeatType::One => Repeat::One,
        MPRepeatType::All => Repeat::All,
        _ => return None,
    }))
}

fn shuffle_command(value: MPShuffleType) -> Option<Cmd> {
    match value {
        MPShuffleType::Off => Some(Cmd::Shuffle(false)),
        MPShuffleType::Items => Some(Cmd::Shuffle(true)),
        _ => None,
    }
}

fn bind(player: &Player, current: Current) -> Vec<Target> {
    let center = unsafe { MPRemoteCommandCenter::sharedCommandCenter() };
    let send = |command: &MPRemoteCommand, make: fn() -> Cmd| {
        let player = player.clone();
        Target::new(command, move |_| {
            player.send(make());
            true
        })
    };
    let play = |toggle| {
        slint::invoke_from_event_loop(move || crate::gui::play_from_controls(toggle)).is_ok()
    };
    let rate = unsafe { center.changePlaybackRateCommand() };
    let rates = NSArray::from_retained_slice(&SPEEDS.map(NSNumber::new_f32));
    unsafe { rate.setSupportedPlaybackRates(&rates) };
    let speed = player.clone();
    let position = player.clone();
    let set_rate = Target::new(&rate, move |event| {
        let Some(event) = event.downcast_ref::<MPChangePlaybackRateCommandEvent>() else {
            return false;
        };
        let value = unsafe { event.playbackRate() };
        if !SPEEDS.contains(&value) {
            return false;
        }
        speed.send(Cmd::Speed(value));
        true
    });
    let p = player.clone();
    let repeat = unsafe { center.changeRepeatModeCommand() };
    let set_repeat = Target::new(&repeat, move |event| {
        let Some(event) = event.downcast_ref::<MPChangeRepeatModeCommandEvent>() else {
            return false;
        };
        let Some(command) = repeat_command(unsafe { event.repeatType() }) else {
            return false;
        };
        p.send(command);
        true
    });
    let p = player.clone();
    let shuffle = unsafe { center.changeShuffleModeCommand() };
    let set_shuffle = Target::new(&shuffle, move |event| {
        let Some(event) = event.downcast_ref::<MPChangeShuffleModeCommandEvent>() else {
            return false;
        };
        let Some(command) = shuffle_command(unsafe { event.shuffleType() }) else {
            return false;
        };
        p.send(command);
        true
    });
    let command = unsafe { center.changePlaybackPositionCommand() };
    let jump = Target::new(&command, move |event| {
        let Some(event) = event.downcast_ref::<MPChangePlaybackPositionCommandEvent>() else {
            return false;
        };
        let Some(command) = seek(&current, unsafe { event.positionTime() }) else {
            return false;
        };
        position.send(command);
        true
    });
    unsafe {
        vec![
            Target::new(&center.playCommand(), move |_| play(false)),
            Target::new(&center.togglePlayPauseCommand(), move |_| play(true)),
            send(&center.pauseCommand(), || Cmd::Pause),
            send(&center.stopCommand(), || Cmd::Pause),
            send(&center.nextTrackCommand(), || Cmd::Next),
            send(&center.previousTrackCommand(), || Cmd::Prev),
            set_rate,
            set_repeat,
            set_shuffle,
            jump,
        ]
    }
}

type Info = NSMutableDictionary<NSString, AnyObject>;

#[derive(Default)]
struct Card {
    clock: Option<MediaClock>,
    info: Option<Retained<Info>>,
    track: Option<Track>,
    art: Rc<Cell<Option<Image>>>,
    duration: f32,
}

impl Card {
    fn update(&mut self, state: &Shared, images: &Images, now: Instant) -> bool {
        let Some(track) = state.track.as_ref() else {
            if self.track.is_none() {
                return false;
            }
            images.dismiss(ImageTarget::NowPlaying);
            *self = Self::default();
            return true;
        };
        let duration = state.media_duration();
        let changed = self.track.as_ref().is_none_or(|old| !old.same_media(track));
        if changed {
            self.info = None;
            self.track = Some(track.clone());
            self.art = Rc::default();
            let pending = Rc::downgrade(&self.art);
            images.media_cover(track, move |image| {
                if let Some(slot) = pending.upgrade() {
                    slot.set(Some(image.clone()));
                }
            });
        }
        let clock = MediaClock::new(state, now);
        let picture = self.art.take();
        if !changed
            && picture.is_none()
            && self.duration == duration
            && self
                .clock
                .as_ref()
                .is_some_and(|last| !last.should_sync(&clock, None))
        {
            return false;
        }
        let info = self.info.get_or_insert_with(Info::new);
        unsafe {
            if changed {
                info.insert(
                    MPMediaItemPropertyTitle,
                    &NSString::from_str(&track.media_title()),
                );
                info.insert(
                    MPMediaItemPropertyArtist,
                    &NSString::from_str(&track.artists),
                );
                info.insert(
                    MPMediaItemPropertyAlbumTitle,
                    &NSString::from_str(&track.album_title),
                );
            }
            if changed || self.duration != duration {
                info.insert(
                    MPMediaItemPropertyPlaybackDuration,
                    &NSNumber::new_f64(duration.into()),
                );
            }
            if let Some(art) = picture.as_ref().and_then(artwork) {
                info.insert(MPMediaItemPropertyArtwork, &art);
            }
            info.insert(
                MPNowPlayingInfoPropertyElapsedPlaybackTime,
                &NSNumber::new_f64(clock.position.into()),
            );
            info.insert(
                MPNowPlayingInfoPropertyPlaybackRate,
                &NSNumber::new_f64(clock.rate.into()),
            );
        }
        self.duration = duration;
        self.clock = Some(clock);
        true
    }
}

pub struct Session {
    center: Retained<MPNowPlayingInfoCenter>,
    targets: Vec<Target>,
    current: Current,
    modes: Option<(Repeat, bool)>,
    card: Card,
}

impl Session {
    pub fn new(player: &Player) -> Self {
        let current = Current::default();
        Self {
            center: unsafe { MPNowPlayingInfoCenter::defaultCenter() },
            targets: bind(player, current.clone()),
            current,
            modes: None,
            card: Card::default(),
        }
    }

    pub fn sync(&mut self, state: &Shared, images: &Images) {
        autoreleasepool(|_| {
            let modes = (state.repeat, state.shuffle);
            if self.modes != Some(modes) {
                let repeat = match state.repeat {
                    Repeat::Off => MPRepeatType::Off,
                    Repeat::One => MPRepeatType::One,
                    Repeat::All => MPRepeatType::All,
                };
                let shuffle = if state.shuffle {
                    MPShuffleType::Items
                } else {
                    MPShuffleType::Off
                };
                unsafe {
                    let center = MPRemoteCommandCenter::sharedCommandCenter();
                    center
                        .changeRepeatModeCommand()
                        .setCurrentRepeatType(repeat);
                    center
                        .changeShuffleModeCommand()
                        .setCurrentShuffleType(shuffle);
                }
                self.modes = Some(modes);
            }
            if !self.card.update(state, images, Instant::now()) {
                return;
            }
            if let Ok(mut id) = self.current.lock() {
                *id = state.track.as_ref().map(|track| track.id.clone());
            }
            let status = if self.card.info.is_none() {
                MPNowPlayingPlaybackState::Stopped
            } else if state.playing {
                MPNowPlayingPlaybackState::Playing
            } else {
                MPNowPlayingPlaybackState::Paused
            };
            unsafe {
                self.center
                    .setNowPlayingInfo(self.card.info.as_deref().map(|info| &**info));
                self.center.setPlaybackState(status);
            }
        });
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.targets.clear();
        if self.card.info.is_some() {
            unsafe {
                self.center
                    .setPlaybackState(MPNowPlayingPlaybackState::Stopped);
                self.center.setNowPlayingInfo(None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2::rc::Weak;
    use slint::SharedPixelBuffer;
    use std::time::Duration;

    fn state() -> Shared {
        let mut state = Shared::default();
        state.track = crate::api::parse_track(&serde_json::json!({
            "id": "42", "title": "Песня", "durationMs": 180000,
            "coverUri": "avatars.mds.yandex.net/test/one/%%"
        }));
        state.position = 2.0;
        state.speed = 1.25;
        state.playing = true;
        state
    }

    fn number(card: &Card, key: &NSString) -> f64 {
        card.info
            .as_ref()
            .unwrap()
            .objectForKey(key)
            .unwrap()
            .downcast_ref::<NSNumber>()
            .unwrap()
            .as_f64()
    }

    #[test]
    fn artwork_release_drops_the_picture_retained_by_the_system_handler() {
        for (width, height) in [(1, 1), (64, 32), (400, 400)] {
            let (image, art) = autoreleasepool(|_| {
                let picture = Image::from_rgba8(SharedPixelBuffer::new(width, height));
                let art = artwork(&picture).unwrap();
                let size = NSSize::new(width.into(), height.into());
                let image = unsafe { art.imageWithSize(size) }.unwrap();
                assert_eq!(image.size(), size);
                (Weak::from_retained(&image), Weak::from_retained(&art))
            });
            assert!(image.load().is_none());
            assert!(art.load().is_none());
        }
        assert!(artwork(&Image::default()).is_none());
    }

    #[test]
    fn remote_modes_only_accept_supported_playback_options() {
        for (value, mode) in [
            (MPRepeatType::Off, Repeat::Off),
            (MPRepeatType::One, Repeat::One),
            (MPRepeatType::All, Repeat::All),
        ] {
            assert!(matches!(repeat_command(value), Some(Cmd::Repeat(r)) if r == mode));
        }
        assert!(repeat_command(MPRepeatType(63)).is_none());
        assert!(matches!(
            shuffle_command(MPShuffleType::Off),
            Some(Cmd::Shuffle(false))
        ));
        assert!(matches!(
            shuffle_command(MPShuffleType::Items),
            Some(Cmd::Shuffle(true))
        ));
        assert!(shuffle_command(MPShuffleType::Collections).is_none());
    }

    #[test]
    fn mac_clock_only_resyncs_on_rate_pause_seek_and_drift() {
        autoreleasepool(|_| {
            let mut state = state();
            let images = Images::isolated();
            let mut card = Card::default();
            let at = Instant::now();
            let rate = unsafe { MPNowPlayingInfoPropertyPlaybackRate };
            let elapsed = unsafe { MPNowPlayingInfoPropertyElapsedPlaybackTime };
            let duration = unsafe { MPMediaItemPropertyPlaybackDuration };
            assert!(card.update(&state, &images, at));
            assert_eq!(number(&card, rate), 1.25);
            assert_eq!(number(&card, duration), 180.0);
            for tick in 1..=240 {
                state.position = 2.0 + tick as f32 * 0.3125;
                assert!(!card.update(&state, &images, at + Duration::from_millis(tick * 250)));
            }
            let at = at + Duration::from_secs(60);
            state.playing = false;
            assert!(card.update(&state, &images, at));
            assert_eq!(number(&card, rate), 0.0);
            assert!(!card.update(&state, &images, at + Duration::from_secs(4)));
            state.position += 0.25;
            state.completed_seeks += 1;
            let at = at + Duration::from_secs(6);
            assert!(card.update(&state, &images, at));
            assert_eq!(number(&card, elapsed), f64::from(state.position));
            state.speed = 0.75;
            state.playing = true;
            assert!(card.update(&state, &images, at));
            assert_eq!(number(&card, rate), 0.75);
            state.position += 3.0;
            assert!(card.update(&state, &images, at));
            assert_eq!(number(&card, elapsed), f64::from(state.position));
            state.track = None;
            assert!(card.update(&state, &images, at));
            assert!(card.info.is_none());
            assert!(!card.update(&state, &images, at));
        });
    }

    #[test]
    fn replacing_an_album_cannot_reuse_old_artwork_or_skip_the_title_update() {
        autoreleasepool(|_| {
            let mut state = state();
            let images = Images::isolated();
            let mut card = Card::default();
            let at = Instant::now();
            let art = unsafe { MPMediaItemPropertyArtwork };
            assert!(card.update(&state, &images, at));
            images.paint_pending();
            assert!(card.update(&state, &images, at));
            assert!(card.info.as_ref().unwrap().objectForKey(art).is_some());
            let track = state.track.as_mut().unwrap();
            track.cover = None;
            track.version = "Live".into();
            assert!(card.update(&state, &images, at));
            let info = card.info.as_ref().unwrap();
            assert!(info.objectForKey(art).is_none());
            let title = info
                .objectForKey(unsafe { MPMediaItemPropertyTitle })
                .unwrap();
            assert_eq!(
                title.downcast_ref::<NSString>().unwrap().to_string(),
                "Песня (Live)"
            );
            state.track.as_mut().unwrap().cover =
                Some("avatars.mds.yandex.net/test/late/%%".into());
            assert!(card.update(&state, &images, at));
            state.track.as_mut().unwrap().cover = None;
            assert!(card.update(&state, &images, at));
            images.paint_pending();
            assert!(!card.update(&state, &images, at));
            assert!(card.info.as_ref().unwrap().objectForKey(art).is_none());
        });
    }

    #[test]
    fn mac_seek_keeps_the_displayed_id_and_rejects_invalid_times() {
        let current = Current::default();
        assert!(seek(&current, 10.0).is_none());
        *current.lock().unwrap() = Some("42".into());
        for pos in [-1.0, f64::NAN, f64::INFINITY, f64::MAX] {
            assert!(seek(&current, pos).is_none());
        }
        let cmd = seek(&current, 0.75);
        *current.lock().unwrap() = Some("other".into());
        assert!(matches!(cmd, Some(Cmd::SeekTrack { id, seconds: 0.75 }) if id == "42"));
    }
}
