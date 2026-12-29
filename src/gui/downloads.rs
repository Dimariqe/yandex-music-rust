use super::*;
use crate::downloads::Catalog;
use crate::player::TrackSequence;
use std::path::PathBuf;

#[derive(Default)]
pub(super) struct State {
    catalog: Arc<Catalog>,
    view: TrackSequence,
    visible: std::ops::Range<usize>,
    stop: Arc<AtomicBool>,
    revision: Arc<std::sync::atomic::AtomicU64>,
    requested: Option<u64>,
    filters: Option<(SharedString, i32)>,
    timer: Option<Timer>,
    next_check: Option<Instant>,
}

impl State {
    fn wait_for_filter(&mut self, filters: (SharedString, i32), select: impl FnOnce() -> u64) -> bool {
        if self.filters.as_ref() == Some(&filters) {
            return false;
        }
        self.requested = Some(select());
        true
    }

    fn apply(
        &mut self,
        revision: u64,
        filters: (SharedString, i32),
        tracks: &TrackSequence,
        offset: f32,
    ) -> Option<(f32, Option<u64>)> {
        if self.revision.load(Ordering::Acquire) != revision {
            return None;
        }
        let offset = if self.filters.as_ref() == Some(&filters) {
            anchored_offset(offset, &self.view, tracks)
        } else {
            0.0
        };
        self.filters = Some(filters);
        self.view = tracks.clone();
        self.visible = 0..0;
        let play = self.requested.take().filter(|_| !tracks.is_empty());
        Some((offset, play))
    }
}

#[test]
fn play_all_follows_the_latest_download_filter_once_and_ignores_empty_results() {
    let mut state = State::default();
    let all: TrackSequence = (1..=4).map(|i| {
        Track::on_device(format!("{i}.wav").into(), format!("Трек {i}"), "Артист".into())
    }).collect();
    let old = (SharedString::new(), 0);
    let search = (SharedString::from("трек 3"), 1);
    let only: TrackSequence = std::iter::once(all[2].clone()).collect();
    state.apply(0, old.clone(), &all, 0.0).unwrap();
    assert!(!state.wait_for_filter(old.clone(), || unreachable!()));
    assert!(state.wait_for_filter(search.clone(), || 9));
    state.revision.fetch_add(1, Ordering::Release);
    assert!(state.apply(0, old, &all, 0.0).is_none());
    assert_eq!(state.apply(1, search.clone(), &only, -56.0), Some((0.0, Some(9))));
    assert_eq!(state.view.len(), 1);
    assert_eq!(state.view[0].id, all[2].id);
    assert_eq!(state.apply(1, search, &only, 0.0), Some((0.0, None)));
    let missing = (SharedString::from("нет"), 1);
    assert!(state.wait_for_filter(missing.clone(), || 12));
    assert_eq!(state.apply(1, missing, &TrackSequence::default(), 0.0), Some((0.0, None)));
    assert!(state.requested.is_none());
}

#[test]
fn refresh_keeps_the_same_song_at_the_top_when_the_library_changes() {
    let tracks: Vec<_> = (0..15)
        .map(|i| {
            Track::on_device(
                format!("{i}.mp3").into(),
                format!("Запись {i}"),
                "Артист".into(),
            )
        })
        .collect();
    let later: TrackSequence = tracks[3..].iter().cloned().collect();
    let tracks = TrackSequence::from(tracks);
    let offset = -5.0 * 56.0 - 8.0;
    assert_eq!(anchored_offset(offset, &tracks, &tracks), offset);
    assert_eq!(
        anchored_offset(offset, &later, &tracks),
        offset - 3.0 * 56.0
    );
    assert_eq!(
        anchored_offset(offset, &tracks, &later),
        offset + 3.0 * 56.0
    );
    assert_eq!(
        anchored_offset(offset, &tracks, &TrackSequence::default()),
        0.0
    );
    assert_eq!(anchored_offset(0.0, &later, &tracks), 0.0);
}

fn selected_folder(input: &str) -> Result<String, &'static str> {
    let path = PathBuf::from(input);
    let path = if let Ok(relative) = path.strip_prefix("~") {
        std::env::home_dir().ok_or("Не удалось открыть домашнюю папку")?.join(relative)
    } else {
        path
    };
    if !path.is_absolute() {
        return Err("Укажите полный путь к папке");
    }
    std::fs::read_dir(&path).map_err(|_| "Папка недоступна. Проверьте путь и права доступа")?;
    path.into_os_string().into_string().map_err(|_| "Не удалось прочитать путь")
}

#[test]
fn manual_folder_choice_preserves_paths_and_rejects_non_directories() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("Мои загрузки #1");
    assert!(selected_folder(dir.to_str().unwrap()).is_err());
    std::fs::create_dir(&dir).unwrap();
    assert_eq!(selected_folder(dir.to_str().unwrap()).unwrap(), dir.to_str().unwrap());
    let file = dir.join("song.mp3");
    std::fs::write(&file, []).unwrap();
    assert!(selected_folder(file.to_str().unwrap()).is_err());
    for name in ["", ".", "file:///music", "~other", "relative/path"] {
        assert!(selected_folder(name).is_err());
    }
    if let Some(home) = std::env::home_dir().filter(|h| h.is_dir()) {
        assert_eq!(PathBuf::from(selected_folder("~").unwrap()), home);
    }
}

pub(super) fn bind(app: &App<'_>) {
    app.on_accept_folder(|| with_ctx(|c| c.accept_folder()));
    app.on_download_action(|action| with_ctx(|c| c.download_action(&action)));
    app.on_download_pick(|i, action| with_ctx(|c| c.download_pick(i, &action)));
    app.on_visible_downloads(|first, last| with_ctx(|c| c.visible_downloads(first, last)));
    app.on_download_menu(|i, x, y| {
        with_ctx(|c| {
            let Some(track) = c.st.borrow().downloads.view.get(i as usize).cloned() else { return };
            c.open_menu_for(track, x, y, true);
        });
    });
}

fn anchored_offset(offset: f32, previous: &TrackSequence, next: &TrackSequence) -> f32 {
    const ROW: f32 = 56.0;
    if offset >= 0.0 || !offset.is_finite() || next.is_empty() {
        return 0.0;
    }
    let top = (-offset / ROW).floor() as usize;
    let Some(anchor) = previous.get(top) else {
        return 0.0;
    };
    if next.get(top).is_some_and(|t| t.id == anchor.id) {
        return offset;
    }
    let row = next
        .iter()
        .position(|t| t.id == anchor.id)
        .unwrap_or_else(|| top.min(next.len() - 1));
    -(row as f32 * ROW + (-offset % ROW))
}

fn summary(catalog: &Catalog, count: usize) -> String {
    let n = catalog.tracks.len();
    let mut label = if n == 0 {
        String::new()
    } else if count < n {
        format!("Найдено {count} из {n}")
    } else {
        let mb = catalog.bytes as f64 / (1 << 20) as f64;
        let size = if mb >= 1024.0 {
            format!("{:.1} ГБ", mb / 1024.0).replace('.', ",")
        } else if mb < 1.0 {
            format!("{} КБ", catalog.bytes.div_ceil(1024))
        } else {
            format!("{mb:.0} МБ")
        };
        format!("{} · {size}", tracks_word(n as u64))
    };
    if catalog.skipped > 0 {
        if !label.is_empty() {
            label.push_str(" · ");
        }
        label.push_str(&format!("Не удалось открыть {}", catalog.skipped));
    }
    label
}

impl Ctx {
    pub(super) fn leave_downloads(&self) {
        let mut st = self.st.borrow_mut();
        let lite = st.cfg.mode == "lite";
        let d = &mut st.downloads;
        d.stop.store(true, Ordering::Release);
        d.timer = None;
        d.revision.fetch_add(1, Ordering::Release);
        d.requested = None;
        if !d.catalog.cacheable(lite) {
            d.catalog = Default::default();
        }
        d.view = Default::default();
        d.visible = 0..0;
        self.images.keep_downloads(0..0);
        d.filters = None;
        d.next_check = None;
        drop(st);
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_downloads(ModelRc::default());
        app.set_download_offset(0.0);
        app.set_download_query(SharedString::new());
        app.set_download_scan(SharedString::new());
        app.set_download_error(SharedString::new());
        app.set_download_summary(SharedString::new());
    }

    pub(super) fn refresh_saved_tracks(self: &Rc<Self>, app: &App<'_>) {
        if !app.get_transfer_active() {
            return;
        }
        let progress = self.st.borrow_mut().transfers.progress();
        if let Some((status, fraction)) = progress {
            app.set_downloads_status(status);
            app.set_transfer_progress(fraction);
        }
        if app.get_page() != Page::Downloads || !app.get_download_scan().is_empty() {
            return;
        }
        let st = self.st.borrow();
        if st
            .downloads
            .next_check
            .is_some_and(|at| Instant::now() < at)
            || !st.transfers.take_changes()
        {
            return;
        }
        drop(st);
        self.refresh_downloads();
    }

    pub(super) fn refresh_downloads(self: &Rc<Self>) {
        self.scan_downloads(false);
    }

    fn apply_catalog(self: &Rc<Self>, catalog: Catalog) {
        self.images.set_library(&catalog);
        if !catalog.retains_artwork {
            let ui = self.ui();
            let app = ui.global::<App>();
            if app.get_local_track() {
                let current = app.get_track_id();
                if let Some(track) = catalog.tracks.iter().find(|t| t.id == current.as_str()) {
                    self.set_player_artwork(Some(track));
                }
            }
            if self.st.borrow_mut().queue_snapshot.take_if(|(tracks, _)| {
                tracks.iter().any(|t| t.local.is_some())
            }).is_some() {
                app.set_queue(ModelRc::default());
            }
        }
        self.st.borrow_mut().downloads.catalog = Arc::new(catalog);
        self.download_filter(false);
    }

    fn scan_downloads(self: &Rc<Self>, force_artwork: bool) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_page() != Page::Downloads {
            return;
        }
        let root = music_dir(&self.st.borrow().cfg);
        let changed = self.st.borrow().downloads.catalog.root != root;
        if changed {
            self.leave_downloads();
            self.st.borrow_mut().downloads.catalog = Default::default();
        }
        let stop = Arc::new(AtomicBool::new(false));
        let old = {
            let mut st = self.st.borrow_mut();
            let d = &mut st.downloads;
            d.stop.store(true, Ordering::Release);
            d.stop = stop.clone();
            d.catalog.clone()
        };
        app.set_download_error(SharedString::new());
        app.set_download_scan("Проверяем папку…".into());
        let work = move || {
            let started = Instant::now();
            let result = Catalog::scan(root, &old, &stop, |i, n| {
                let cancel = stop.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    with_ctx(|c| {
                        if !cancel.load(Ordering::Acquire) {
                            c.ui()
                                .global::<App>()
                                .set_download_scan(format!("Проверено {i} из {n}").into());
                        }
                    })
                });
            });
            if stop.load(Ordering::Acquire) {
                return;
            }
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| {
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    let ui = c.ui();
                    let app = ui.global::<App>();
                    app.set_download_scan(SharedString::new());
                    let pause = started
                        .elapsed()
                        .saturating_mul(5)
                        .clamp(Duration::from_secs(2), Duration::from_secs(15));
                    c.st.borrow_mut().downloads.next_check = Some(Instant::now() + pause);
                    match result {
                        Ok(mut catalog) => {
                            catalog.retains_artwork &= !force_artwork;
                            c.apply_catalog(catalog);
                        }
                        Err(message) => app.set_download_error(message.into()),
                    }
                })
            });
        };
        if std::thread::Builder::new()
            .name("library".into())
            .spawn(work)
            .is_err()
        {
            app.set_download_scan(SharedString::new());
            app.set_download_error("Не удалось прочитать папку. Нажмите «Обновить»".into());
        }
    }

    fn download_filter(self: &Rc<Self>, debounce: bool) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let query = app.get_download_query().trim().to_owned();
        let order = app.get_download_order();
        let (catalog, revision) = {
            let mut st = self.st.borrow_mut();
            let d = &mut st.downloads;
            d.timer = None;
            let revision = d.revision.fetch_add(1, Ordering::Release).wrapping_add(1);
            if debounce {
                let timer = Timer::default();
                timer.start(TimerMode::SingleShot, Duration::from_millis(130), || {
                    with_ctx(|c| c.download_filter(false));
                });
                d.timer = Some(timer);
                return;
            }
            (d.catalog.clone(), revision)
        };
        if catalog.tracks.len() < 512 || (query.is_empty() && order == 0) {
            self.show_downloads(revision, catalog.select(&query, order));
        } else {
            let current = self.st.borrow().downloads.revision.clone();
            crate::net::library(move || {
                if revision != current.load(Ordering::Acquire) {
                    return;
                }
                let tracks = catalog.select(&query, order);
                let _ = slint::invoke_from_event_loop(move || {
                    with_ctx(|c| c.show_downloads(revision, tracks));
                });
            });
        }
    }

    fn show_downloads(self: &Rc<Self>, revision: u64, tracks: TrackSequence) {
        let mut st = self.st.borrow_mut();
        let d = &mut st.downloads;
        let ui = self.ui();
        let app = ui.global::<App>();
        let filters = (app.get_download_query(), app.get_download_order());
        let Some((offset, requested)) = d.apply(revision, filters, &tracks, app.get_download_offset()) else {
            return;
        };
        let label = summary(&d.catalog, tracks.len());
        drop(st);
        self.images.keep_downloads(0..0);
        let rows = Rc::new(TrackRows::new(self.player.clone()));
        rows.replace_sequence(tracks);
        app.set_download_summary(label.into());
        app.set_downloads(ModelRc::from(rows));
        app.set_download_offset(offset);
        app.set_download_revision(app.get_download_revision().wrapping_add(1));
        if requested.is_some_and(|id| self.player.selected(id)) {
            self.download_pick(0, "all");
        }
    }

    fn visible_downloads(&self, first: i32, last: i32) {
        let (old, visible) = {
            let mut st = self.st.borrow_mut();
            let d = &mut st.downloads;
            let start = (first.max(0) as usize).min(d.view.len());
            let end = (last.max(0) as usize).clamp(start, d.view.len());
            let range = start..end;
            if d.visible == range {
                return;
            }
            (std::mem::replace(&mut d.visible, range.clone()), range)
        };
        for i in visible.clone().filter(|i| !old.contains(i)) {
            self.download_cover(i);
        }
        self.images.keep_downloads(visible);
    }

    fn download_cover(&self, i: usize) {
        let track = self.st.borrow().downloads.view.get(i).cloned();
        let Some(t) = track else { return };
        let ui = self.ui();
        let model = ui.global::<App>().get_downloads();
        if model
            .row_data(i)
            .is_none_or(|item| item.cover.size().width > 0)
        {
            return;
        }
        let id = t.id.clone();
        let version = ui.global::<App>().get_download_revision();
        self.images
            .download_row(&t, self.size_for(40.0), i, move |img| {
                with_ctx(|c| {
                    let ui = c.ui();
                    let app = ui.global::<App>();
                    if version == app.get_download_revision() {
                        let model = app.get_downloads();
                        if let Some(mut item) = model.row_data(i).filter(|item| item.id == id) {
                            item.cover = img.clone();
                            model.set_row_data(i, item);
                        }
                    }
                })
            });
    }

    pub(super) fn download_pick(self: &Rc<Self>, i: i32, action: &str) {
        let Ok(i) = usize::try_from(i) else { return };
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_page() != Page::Downloads {
            return;
        }
        let tracks = {
            let mut st = self.st.borrow_mut();
            let d = &mut st.downloads;
            if action == "all" && d.wait_for_filter(
                (app.get_download_query(), app.get_download_order()),
                || self.player.select(),
            ) {
                drop(st);
                self.download_filter(false);
                return;
            }
            d.view.clone()
        };
        let Some(t) = tracks.get(i) else { return };
        match action {
            "folder" => self.open_track_folder(t),
            "next" if app.get_has_track() => {
                self.player.send(Cmd::Enqueue {
                    track: t.clone(),
                    next: true,
                });
                self.toast("Трек будет следующим");
            }
            "play" if app.get_has_track() && app.get_track_id() == t.id => {
                self.player.send(Cmd::PlayPause);
            }
            "play" | "all" => {
                self.st.borrow_mut().trailer = None;
                self.player.send(Cmd::PlayDownloads { tracks, start: i });
                self.start();
            }
            _ => {}
        }
    }

    pub(super) fn open_track_folder(&self, t: &Track) {
        if let Some(dir) = t.local.as_ref().and_then(|path| path.parent()) {
            self.open_download_dir(dir.to_owned());
        }
    }

    fn open_download_dir(&self, path: PathBuf) {
        crate::net::library(move || {
            let message = if !path.is_absolute() || !path.is_dir() {
                "Папка недоступна. Выберите другую папку"
            } else if !sys::open_folder(&path) {
                "Не удалось открыть папку в файловом менеджере"
            } else {
                return;
            };
            let _ = slint::invoke_from_event_loop(move || with_ctx(|c| c.toast(message)));
        });
    }

    fn accept_folder(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_folder_busy() || !app.get_folder_open() {
            return;
        }
        let input = app.get_folder_path().to_string();
        app.set_folder_busy(true);
        crate::net::library(move || {
            let result = selected_folder(&input);
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| {
                    let ui = c.ui();
                    let app = ui.global::<App>();
                    if !app.get_folder_open() || !app.get_folder_busy() || app.get_folder_path() != input {
                        return;
                    }
                    app.set_folder_busy(false);
                    match result {
                        Err(e) => app.set_folder_error(e.into()),
                        Ok(dir) => {
                            app.set_folder_open(false);
                            c.set_download_folder(dir);
                        }
                    }
                });
            });
        });
    }

    pub(super) fn set_download_folder(self: &Rc<Self>, dir: String) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_download_dir() == dir {
            return;
        }
        if self.st.borrow().transfers.running() {
            self.toast("Сначала остановите скачивание");
            return;
        }
        app.set_download_dir(dir.clone().into());
        let pending = self.st.borrow().transfers.pending();
        if pending > 0 {
            app.set_downloads_status(format!("В ожидании {pending}").into());
            app.set_transfer_retry("Продолжить".into());
        } else {
            app.set_downloads_status(SharedString::new());
            app.set_transfer_retry(SharedString::new());
        }
        {
            let mut st = self.st.borrow_mut();
            st.cfg.download_dir = dir;
            st.cfg.save();
        }
        self.refresh_downloads();
    }

    fn download_action(self: &Rc<Self>, action: &str) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_page() != Page::Downloads {
            return;
        }
        match action {
            "cancel" if app.get_transfer_active() => self.cancel_transfer(),
            "retry" => self.resume_transfer(),
            "dismiss" if !app.get_transfer_active() => {
                self.st.borrow_mut().transfers.reset();
                app.set_transfer_retry(SharedString::new());
                app.set_downloads_status(SharedString::new());
            }
            "close" if app.get_logged_out() => self.navigate(Page::Wave, None, false),
            "close" if app.get_can_back() => self.go_back(),
            "close" => self.navigate(Page::Collection, None, false),
            "folder" => self.setting("download-dir"),
            "open" => {
                let dir = music_dir(&self.st.borrow().cfg);
                self.open_download_dir(dir);
            }
            "refresh" if app.get_download_scan().is_empty() => {
                self.scan_downloads(true);
            }
            "search" | "filter" | "sort" => {
                self.st.borrow_mut().downloads.requested = None;
                if action == "sort" {
                    app.set_download_order((app.get_download_order() + 1) % 3);
                }
                self.download_filter(action == "filter");
            }
            _ => {}
        }
    }
}
