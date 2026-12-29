use super::*;
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct PlaylistEdits {
    pub(super) navigation: u64,
    creating: bool,
    pins: HashMap<String, PinEdit>,
    pub(super) pin_revision: u64,
    pin_read: crate::stream::Pending,
    pub(super) deleting: HashSet<String>,
    fields: HashMap<(String, &'static str), FieldEdit>,
}

impl Ctx {
    pub(super) fn create_playlist(self: &Rc<Self>) {
        let Some(net) = self.st.borrow().net.clone() else {
            return;
        };
        let origin = self.here();
        let navigation = {
            let mut st = self.st.borrow_mut();
            if st.playlist_edits.creating {
                return;
            }
            st.playlist_edits.creating = true;
            st.playlist_edits.navigation
        };
        let title = crate::i18n::tr("Новый плейлист");
        crate::net::background(move || {
            let result = net.api.create_playlist(&net.uid, &title);
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| {
                    if !c.current_session(&net) {
                        return;
                    }
                    c.st.borrow_mut().playlist_edits.creating = false;
                    match result {
                        Ok(pl) => {
                            net.refresh("playlists");
                            net.refresh("collection");
                            if c.st.borrow().playlist_edits.navigation != navigation
                                || c.here() != origin
                            {
                                c.toast(format!("Плейлист «{}» создан", pl.title));
                                return;
                            }
                            let key = format!("playlist:{}:{}", pl.uid, pl.kind);
                            c.st.borrow_mut().rename_key = Some(key.clone());
                            c.navigate(Page::List, Some(key), true);
                        }
                        Err(e) => c.toast(format!(
                            "{}: {e}",
                            crate::i18n::tr("Не удалось создать плейлист")
                        )),
                    }
                })
            });
        });
    }

    pub(super) fn list_delete(self: &Rc<Self>) {
        let Some((uid, kind, _)) = self.own_playlist() else {
            return;
        };
        let Some(net) = self.st.borrow().net.clone() else {
            return;
        };
        let key = format!("playlist:{uid}:{kind}");
        if !self
            .st
            .borrow_mut()
            .playlist_edits
            .deleting
            .insert(key.clone())
        {
            return;
        }
        net.edit_playlist(key.clone(), move |net| {
            let result = net.api.delete_playlist(&uid, &kind);
            let net = net.clone();
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| {
                    if !c.current_session(&net) {
                        return;
                    }
                    c.st.borrow_mut().playlist_edits.deleting.remove(&key);
                    if let Err(e) = result {
                        c.toast(format!(
                            "{}: {e}",
                            crate::i18n::tr("Не удалось удалить плейлист")
                        ));
                        return;
                    }
                    net.forget_playlist(&key);
                    c.playlist_deleted(&key, &uid, &kind);
                    net.refresh("playlists");
                    net.refresh("collection");
                })
            });
        });
    }

    pub(super) fn playlist_deleted(self: &Rc<Self>, target: &str, uid: &str, kind: &str) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let (previous, pins) = {
            let mut st = self.st.borrow_mut();
            let keep = |(page, key): &(Page, Option<String>)| {
                *page != Page::List || key.as_deref() != Some(target)
            };
            st.playlist_edits.pins.remove(target);
            st.playlist_edits.pin_revision += 1;
            st.playlist_edits.fields.retain(|(k, _), _| k != target);
            st.history.retain(keep);
            st.forward.retain(keep);
            st.playlists.retain(|p| p.uid != uid || p.kind != kind);
            if st
                .menu_playlists
                .iter()
                .any(|p| p.uid == uid && p.kind == kind)
            {
                app.set_menu_open(false);
                st.menu_playlists.clear();
            }
            if st.rename_key.as_deref() == Some(target) {
                st.rename_key = None;
            }
            if st
                .pending_list
                .as_ref()
                .is_some_and(|(_, key, _)| key == target)
            {
                st.pending_list = None;
            }
            let pins = st.pins.iter().any(|p| p.target == target).then(|| {
                st.pins
                    .iter()
                    .filter(|p| p.target != target)
                    .cloned()
                    .collect()
            });
            let showing = app.get_page() == Page::List && st.list_key.as_deref() == Some(target);
            let previous = showing.then(|| st.history.pop().unwrap_or((Page::Collection, None)));
            if st.list_key.as_deref() == Some(target) {
                st.list_key = None;
                st.list_shown = None;
                app.set_pinned(false);
            }
            app.set_can_back(!st.history.is_empty());
            app.set_can_forward(!st.forward.is_empty());
            (previous, pins)
        };
        if let Some(pins) = pins {
            self.set_pins(pins);
        }
        if let Some((page, key)) = previous {
            self.navigate(page, key, false);
        } else if app.get_page() == Page::Collection {
            self.refresh_collection();
        }
    }
}

struct FieldEdit {
    confirmed: String,
    desired: String,
    pending: usize,
}

impl Ctx {
    pub(super) fn list_save(self: &Rc<Self>, field: &'static str, text: String) {
        let Some((uid, kind, _)) = self.own_playlist() else {
            return;
        };
        let Some(net) = self.st.borrow().net.clone() else {
            return;
        };
        let target = format!("playlist:{uid}:{kind}");
        let text = text.trim().to_owned();
        let ui = self.ui();
        let app = ui.global::<App>();
        let current = match field {
            "name" if !text.is_empty() => app.get_list_title(),
            "description" => app.get_list_desc_raw(),
            _ => return,
        };
        if text == current.as_str() {
            return;
        }
        {
            let mut st = self.st.borrow_mut();
            if st.playlist_edits.deleting.contains(&target) {
                return;
            }
            let edit = st
                .playlist_edits
                .fields
                .entry((target.clone(), field))
                .or_insert_with(|| FieldEdit {
                    confirmed: current.to_string(),
                    desired: String::new(),
                    pending: 0,
                });
            edit.pending += 1;
            edit.desired = text.clone();
        }
        self.display_playlist_field(&target, field, &text);
        net.edit_playlist(target.clone(), move |net| {
            let result = net.api.set_playlist_field(&uid, &kind, field, &text);
            let net = net.clone();
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| {
                    if !c.current_session(&net) {
                        return;
                    }
                    let saved = {
                        let mut st = c.st.borrow_mut();
                        let key = (target.clone(), field);
                        let Some(edit) = st.playlist_edits.fields.get_mut(&key) else {
                            return;
                        };
                        if result.is_ok() {
                            edit.confirmed = text;
                        }
                        edit.pending -= 1;
                        if edit.pending != 0 {
                            return;
                        }
                        st.playlist_edits.fields.remove(&key).unwrap().confirmed
                    };
                    net.update_playlist_field(&target, field, &saved);
                    c.display_playlist_field(&target, field, &saved);
                    if c.ui().global::<App>().get_page() == Page::Collection {
                        c.refresh_collection();
                    }
                    if let Err(e) = result {
                        let message = if field == "name" {
                            "Не удалось изменить название плейлиста"
                        } else {
                            "Не удалось изменить описание плейлиста"
                        };
                        c.toast(format!("{}: {e}", crate::i18n::tr(message)));
                    }
                    Self::refresh_playlist(&net, &uid, &kind);
                })
            });
        });
    }

    pub(super) fn show_pending_playlist_fields(&self, app: &App) {
        let st = self.st.borrow();
        let Some(key) = &st.list_key else { return };
        for ((target, field), edit) in &st.playlist_edits.fields {
            if target == key {
                Self::set_playlist_text(app, field, &edit.desired);
            }
        }
    }

    fn set_playlist_text(app: &App, field: &str, value: &str) {
        if field == "name" {
            app.set_list_title(value.into());
        } else {
            app.set_list_desc_raw(value.into());
            app.set_list_desc(if value.is_empty() {
                format!("{} ...", crate::i18n::tr("Добавить описание")).into()
            } else {
                value.into()
            });
        }
    }

    fn display_playlist_field(self: &Rc<Self>, target: &str, field: &str, value: &str) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_page() == Page::List && self.st.borrow().list_key.as_deref() == Some(target) {
            Self::set_playlist_text(&app, field, value);
        }
        if field == "name" {
            {
                let mut st = self.st.borrow_mut();
                st.playlist_edits.pin_revision += 1;
                if let Some(pin) = st.playlist_edits.pins.get_mut(target) {
                    pin.info.title = value.to_owned();
                }
            }
            let mut pins = self.st.borrow().pins.clone();
            if let Some(p) = pins
                .iter_mut()
                .find(|p| p.target == target && p.title != value)
            {
                p.title = value.to_owned();
                self.set_pins(pins);
            }
        }
    }
}

struct PinEdit {
    info: Pin,
    desired: bool,
}

impl Ctx {
    pub(super) fn reload_pins(&self) {
        let Some(net) = self.st.borrow().net.clone() else {
            return;
        };
        let (revision, load) = {
            let mut st = self.st.borrow_mut();
            st.playlist_edits.pin_revision += 1;
            (
                st.playlist_edits.pin_revision,
                st.playlist_edits.pin_read.begin(),
            )
        };
        crate::net::background(move || {
            let pins = net.api.pins(&load);
            if load.cancelled() {
                return;
            }
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| {
                    if !c.current_session(&net)
                        || c.st.borrow().playlist_edits.pin_revision != revision
                    {
                        return;
                    }
                    match pins {
                        Ok(pins) => c.set_pins(pins),
                        Err(e) => log(format!("pins: {e}")),
                    }
                })
            });
        });
    }

    pub(super) fn is_pinned(&self, target: &str) -> bool {
        let st = self.st.borrow();
        st.playlist_edits
            .pins
            .get(target)
            .map(|p| p.desired)
            .unwrap_or_else(|| st.pins.iter().any(|p| p.target == target))
    }

    pub(super) fn sync_pin_buttons(&self) {
        let ui = self.ui();
        let app = ui.global::<App>();
        match app.get_page() {
            Page::List => app.set_pinned(self.list_target().is_some_and(|t| self.is_pinned(&t))),
            Page::Artist => app.set_ar_pinned(
                self.st
                    .borrow()
                    .artist_key
                    .as_ref()
                    .is_some_and(|key| self.is_pinned(key)),
            ),
            _ => {}
        }
    }

    fn pin_info(&self, target: &str) -> Option<Pin> {
        let st = self.st.borrow();
        if let Some(pin) = st.pins.iter().find(|p| p.target == target) {
            return Some(pin.clone());
        }
        let ui = self.ui();
        let app = ui.global::<App>();
        let round = target.starts_with("artist:");
        let (title, subtitle, cover) = match app.get_page() {
            Page::Artist => {
                let Some(Data::Artist(a)) = st.artist_shown.as_deref() else {
                    return None;
                };
                (a.name.clone(), "Артист".to_string(), a.cover.clone())
            }
            Page::List => {
                let Some(Data::List(l)) = st.list_shown.as_deref() else {
                    return None;
                };
                let subtitle = if round {
                    "Артист".to_string()
                } else {
                    app.get_list_kind_label().to_string()
                };
                (
                    app.get_list_title().to_string(),
                    subtitle,
                    l.covers.first().cloned(),
                )
            }
            _ => return None,
        };
        Some(Pin {
            target: target.to_owned(),
            title,
            subtitle,
            cover,
            round,
        })
    }

    pub(super) fn toggle_pin(self: &Rc<Self>, target: String) {
        let Some(net) = self.st.borrow().net.clone() else {
            return;
        };
        let desired = !self.is_pinned(&target);
        let busy = {
            let mut st = self.st.borrow_mut();
            if st.playlist_edits.deleting.contains(&target) {
                return;
            }
            if let Some(edit) = st.playlist_edits.pins.get_mut(&target) {
                edit.desired = desired;
                true
            } else {
                false
            }
        };
        if !busy {
            let Some(info) = self.pin_info(&target) else {
                return;
            };
            self.st
                .borrow_mut()
                .playlist_edits
                .pins
                .insert(target.clone(), PinEdit { info, desired });
            Self::write_pin(&net, target, desired);
        }
        self.sync_pin_buttons();
    }

    fn write_pin(net: &Net, target: String, pin: bool) {
        net.edit_playlist(target.clone(), move |net| {
            let result = net.api.pin(&target, pin);
            let net = net.clone();
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| {
                    if !c.current_session(&net) {
                        return;
                    }
                    let Some(edit) = c.st.borrow_mut().playlist_edits.pins.remove(&target) else {
                        return;
                    };
                    if let Err(e) = result {
                        c.sync_pin_buttons();
                        if edit.desired == pin {
                            c.toast(format!("Не удалось закрепить: {e}"));
                        }
                        return;
                    }
                    let mut pins = c.st.borrow().pins.clone();
                    pins.retain(|p| p.target != target);
                    if pin {
                        pins.insert(0, edit.info.clone());
                    }
                    if edit.desired != pin
                        && !c.st.borrow().playlist_edits.deleting.contains(&target)
                    {
                        c.st.borrow_mut()
                            .playlist_edits
                            .pins
                            .insert(target.clone(), edit);
                        Self::write_pin(&net, target, !pin);
                        c.set_pins(pins);
                    } else {
                        c.set_pins(pins);
                        c.reload_pins();
                    }
                })
            });
        });
    }
}
