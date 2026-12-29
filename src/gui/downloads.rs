use super::*;
use crate::downloads::Catalog;
use std::path::PathBuf;

#[derive(Default)]
pub(super) struct State {
    catalog: Arc<Catalog>,
    view: Arc<[Track]>,
    stop: Arc<AtomicBool>,
    revision: u64,
    timer: Option<Timer>,
}

pub(super) fn bind(app: &App<'_>) {
    app.on_download_action(|action| with_ctx(|c| c.download_action(&action)));
    app.on_download_pick(|i, action| with_ctx(|c| c.download_pick(i, &action)));
    app.on_download_cover(|i| with_ctx(|c| c.download_cover(i)));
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
            format!("{:.1} ГБ", mb / 1024.0)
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
        let d = &mut st.downloads;
        d.stop.store(true, Ordering::Release);
        d.timer = None;
        d.revision = d.revision.wrapping_add(1);
        d.catalog = Default::default();
        d.view = Default::default();
        drop(st);
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_downloads(ModelRc::default());
        app.set_download_query(SharedString::new());
        app.set_download_scan(SharedString::new());
        app.set_download_error(SharedString::new());
        app.set_download_summary(SharedString::new());
    }

    pub(super) fn refresh_downloads(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_page() != Page::Downloads {
            return;
        }
        let root = music_dir(&self.st.borrow().cfg);
        let changed = self.st.borrow().downloads.catalog.root != root;
        if changed {
            self.leave_downloads();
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
                    match result {
                        Ok(catalog) => {
                            c.st.borrow_mut().downloads.catalog = Arc::new(catalog);
                            c.download_filter(false);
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
            d.revision = d.revision.wrapping_add(1);
            if debounce {
                let timer = Timer::default();
                timer.start(TimerMode::SingleShot, Duration::from_millis(130), || {
                    with_ctx(|c| c.download_filter(false));
                });
                d.timer = Some(timer);
                return;
            }
            (d.catalog.clone(), d.revision)
        };
        if catalog.tracks.len() < 512 || (query.is_empty() && order == 0) {
            self.show_downloads(revision, catalog.select(&query, order));
        } else {
            let stop = self.st.borrow().downloads.stop.clone();
            crate::net::background(move || {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let tracks = catalog.select(&query, order);
                let _ = slint::invoke_from_event_loop(move || {
                    with_ctx(|c| {
                        if !stop.load(Ordering::Acquire) {
                            c.show_downloads(revision, tracks);
                        }
                    })
                });
            });
        }
    }

    fn show_downloads(&self, revision: u64, tracks: Arc<[Track]>) {
        let mut st = self.st.borrow_mut();
        let d = &mut st.downloads;
        if d.revision != revision {
            return;
        }
        let label = summary(&d.catalog, tracks.len());
        d.view = tracks.clone();
        drop(st);
        let rows = Rc::new(TrackRows::new(self.player.clone()));
        rows.replace(tracks);
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_download_summary(label.into());
        app.set_downloads(ModelRc::from(rows));
        app.set_download_revision(app.get_download_revision().wrapping_add(1));
    }

    fn download_cover(&self, i: i32) {
        let Ok(i) = usize::try_from(i) else { return };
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
            .track(&t, self.size_for(40.0), true, move |img| {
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
        let tracks = self.st.borrow().downloads.view.clone();
        let Some(t) = tracks.get(i) else { return };
        match action {
            "folder" => {
                if let Some(dir) = t.local.as_ref().and_then(|path| path.parent()) {
                    self.open_download_dir(dir.to_owned());
                }
            }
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
                self.player.send(Cmd::PlayList {
                    source: Source::List {
                        kind: ListKind::Tracks,
                        id: "local".into(),
                        title: "Скачанное".into(),
                    },
                    tracks,
                    start: i,
                    selected: true,
                    after: After::Loop,
                });
                self.start();
            }
            _ => {}
        }
    }

    fn open_download_dir(&self, path: PathBuf) {
        crate::net::background(move || {
            if let Some(folder) = path.to_str().filter(|_| path.is_absolute() && path.is_dir()) {
                sys::open_url(folder);
            } else {
                let _ = slint::invoke_from_event_loop(|| with_ctx(|c| {
                    c.toast("Папка недоступна. Выберите другую папку");
                }));
            }
        });
    }

    fn download_action(self: &Rc<Self>, action: &str) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_page() != Page::Downloads {
            return;
        }
        match action {
            "cancel" if app.get_transfer_active() => {
                self.st.borrow().transfers.stop();
                app.set_downloads_status("Останавливаем скачивание…".into());
            }
            "retry" => self.resume_transfer(),
            "dismiss" if !app.get_transfer_active() => {
                self.st.borrow_mut().transfers.reset();
                app.set_transfer_retry(SharedString::new());
                app.set_downloads_status(SharedString::new());
            }
            "close" if app.get_logged_out() => self.navigate(Page::Wave, None, false),
            "close" if app.get_can_back() => self.go_back(),
            "close" => self.navigate(Page::Collection, None, false),
            "folder" => {
                let before = app.get_download_dir();
                self.setting("download-dir");
                if before != app.get_download_dir() {
                    app.set_downloads_status(SharedString::new());
                    self.refresh_downloads();
                }
            }
            "open" => {
                let dir = music_dir(&self.st.borrow().cfg);
                self.open_download_dir(dir);
            }
            "refresh" if app.get_download_scan().is_empty() => self.refresh_downloads(),
            "search" => self.download_filter(false),
            "filter" => self.download_filter(true),
            "sort" => {
                app.set_download_order((app.get_download_order() + 1) % 3);
                self.download_filter(false);
            }
            _ => {}
        }
    }
}
