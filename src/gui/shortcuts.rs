use super::{winit, App, AppWindow, ComponentHandle, Page};
use std::cell::Cell;
use std::time::{Duration, Instant};
use winit::event::Ime;
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};

#[derive(Default)]
pub(super) struct Shortcuts {
    pub modifiers: Cell<ModifiersState>,
    composing: Cell<bool>,
    last: Cell<Option<(KeyCode, Instant)>>,
}

impl Shortcuts {
    pub fn reset(&self) {
        self.modifiers.set(ModifiersState::empty());
        self.composing.set(false);
        self.last.set(None);
    }

    pub fn ime(&self, event: &Ime) {
        self.composing
            .set(matches!(event, Ime::Preedit(text, _) if !text.is_empty()));
    }

    pub fn pressed(&self, ui: &AppWindow, key: PhysicalKey, repeat: bool) -> bool {
        use KeyCode::*;
        let PhysicalKey::Code(code) = key else {
            return false;
        };
        let app = ui.global::<App>();
        if !self.modifiers.get().is_empty()
            || self.composing.get()
            || ui.get_editing_text()
            || app.get_quick_open()
            || app.get_library_open()
            || app.get_list_edit() != 0
            || app.get_menu_open()
            || app.get_eq_open()
            || app.get_about_open()
            || app.get_folder_open()
            || app.get_wave_fact_open()
            || app.get_wave_filters_open()
            || app.get_wave_rooms_open()
            || app.get_account_open()
            || app.get_cover_open()
            || app.get_concert_picker_open()
            || (app.get_logged_out() && app.get_page() != Page::Downloads)
        {
            self.last.set(None);
            return false;
        }
        let now = Instant::now();
        if repeat {
            let Some((last, at)) = self.last.get() else {
                return false;
            };
            if code != last {
                return false;
            }
            let interval = match code {
                KeyN | KeyP => 350,
                KeyL | KeyJ | ArrowRight | ArrowLeft => 120,
                ArrowUp | ArrowDown => 65,
                _ => return true,
            };
            if now.duration_since(at) < Duration::from_millis(interval) {
                return true;
            }
        }
        let track = app.get_has_track();
        let remote = track && !app.get_local_track() && !app.get_logged_out();
        match code {
            KeyK => app.invoke_play_pause(),
            KeyN if track => app.invoke_next(),
            KeyP if track && app.get_can_prev() => app.invoke_prev(),
            KeyL | ArrowRight if track => app.invoke_seek_by(2.0),
            KeyJ | ArrowLeft if track => app.invoke_seek_by(-2.0),
            ArrowUp => app.invoke_set_volume((app.get_volume() + 0.05).min(1.0)),
            ArrowDown => app.invoke_set_volume((app.get_volume() - 0.05).max(0.0)),
            KeyM => app.invoke_toggle_mute(),
            KeyF if remote => app.invoke_like(),
            KeyD if remote && app.get_is_wave() => app.invoke_dislike(),
            KeyS if track && !app.get_is_wave() => app.invoke_toggle_shuffle(),
            KeyR if track && !app.get_is_wave() => app.invoke_cycle_repeat(),
            KeyW | Escape if app.get_fullscreen() => app.set_fullscreen(false),
            KeyW if track && !app.get_mini() => app.invoke_open_fullscreen(0),
            _ => {
                self.last.set(None);
                return false;
            }
        }
        self.last.set(Some((code, now)));
        true
    }
}
