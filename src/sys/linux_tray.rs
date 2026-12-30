//! Трей Linux по протоколу StatusNotifierItem: KDE, GNOME с расширением, waybar и другие панели.
//! Значок живёт в своём потоке, меню для него собирает поток интерфейса: там же и словарь перевода.

use super::{Event, MenuState};
use crate::config::log;
use ksni::blocking::TrayMethods;
use ksni::menu::{MenuItem, StandardItem, SubMenu};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

/// Сколько ждать панель: при входе в систему она запускается позже плеера, а ещё её перезапускают.
const PANEL_WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq)]
enum Entry {
    Item(String, bool, Event),
    Menu(String, Vec<Entry>),
    Separator,
}

struct Service {
    updates: Sender<Vec<Entry>>,
    sent: Vec<Entry>,
    /// Есть ли панель, которая показывает значок.
    online: Arc<AtomicBool>,
}

struct Tray {
    on_event: Rc<dyn Fn(Event)>,
    state: Box<dyn Fn() -> MenuState>,
    service: Option<Service>,
}

thread_local! {
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
}

struct Icon {
    menu: Vec<Entry>,
    online: Arc<AtomicBool>,
}

impl ksni::Tray for Icon {
    fn id(&self) -> String {
        env!("CARGO_PKG_NAME").into()
    }

    fn title(&self) -> String {
        env!("APP_NAME").into()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip { title: env!("APP_NAME").into(), ..Default::default() }
    }

    /// Картинка из программы, а не имя из темы: у AppImage и сборки из исходников значка в теме нет.
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let files: [&[u8]; 3] = [
            include_bytes!("../../packaging/icons/32.png"),
            include_bytes!("../../packaging/icons/48.png"),
            include_bytes!("../../packaging/icons/64.png"),
        ];
        files.into_iter().filter_map(|png| image::load_from_memory(png).ok()).map(|img| {
            let img = img.to_rgba8();
            let (width, height) = (img.width() as i32, img.height() as i32);
            let mut data = img.into_raw();
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel.rotate_right(1);
            }
            ksni::Icon { width, height, data }
        }).collect()
    }

    fn activate(&mut self, _: i32, _: i32) {
        emit(Event::Toggle);
    }

    fn secondary_activate(&mut self, _: i32, _: i32) {
        emit(Event::PlayPause);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        items(&self.menu)
    }

    fn watcher_online(&self) {
        self.online.store(true, Ordering::Release);
    }

    fn watcher_offline(&self, _: ksni::OfflineReason) -> bool {
        self.online.store(false, Ordering::Release);
        show_if_lost();
        true
    }
}

fn items(entries: &[Entry]) -> Vec<MenuItem<Icon>> {
    entries.iter().map(|entry| match entry {
        Entry::Item(label, enabled, event) => {
            let event = *event;
            StandardItem {
                label: label.clone(),
                enabled: *enabled,
                activate: Box::new(move |_: &mut Icon| emit(event)),
                ..Default::default()
            }.into()
        }
        Entry::Menu(label, submenu) => SubMenu { label: label.clone(), submenu: items(submenu), ..Default::default() }.into(),
        Entry::Separator => MenuItem::Separator,
    }).collect()
}

fn entries(s: &MenuState) -> Vec<Entry> {
    let item = |text: &str, enabled, event| Entry::Item(crate::i18n::tr(text), enabled, event);
    vec![
        item(if s.minimized { "Развернуть" } else { "Свернуть" }, true, Event::Toggle),
        item("Проверить обновления", true, Event::Updates),
        Entry::Separator,
        item(if s.playing { "Пауза" } else { "Воспроизведение" }, true, Event::PlayPause),
        item("Предыдущая песня", s.can_prev, Event::Prev),
        item("Следующая песня", s.can_next, Event::Next),
        Entry::Separator,
        Entry::Menu(crate::i18n::tr("О приложении"), vec![
            item("Пользовательское соглашение", true, Event::Terms),
            item("Правила рекомендаций", true, Event::Recommendations),
            item("Чат с поддержкой", true, Event::Support),
        ]),
        Entry::Separator,
        item("Закрыть приложение", true, Event::Quit),
    ]
}

/// Запомнить обработчики. Сам значок появляется после `set_visible(true)`.
pub fn install(on_event: impl Fn(Event) + 'static, state: impl Fn() -> MenuState + 'static) {
    TRAY.with(|t| *t.borrow_mut() = Some(Tray { on_event: Rc::new(on_event), state: Box::new(state), service: None }));
}

pub fn set_visible(on: bool) {
    TRAY.with(|t| {
        let mut t = t.borrow_mut();
        let Some(t) = t.as_mut() else { return };
        if !on {
            // Поток значка завершится, когда закроется канал.
            t.service = None;
        } else if t.service.is_none() {
            let menu = entries(&(t.state)());
            let (updates, rx) = channel();
            let online = Arc::new(AtomicBool::new(true));
            let icon = Icon { menu: menu.clone(), online: online.clone() };
            match std::thread::Builder::new().name("tray".into()).spawn(move || serve(icon, rx)) {
                Ok(_) => t.service = Some(Service { updates, sent: menu, online }),
                Err(e) => log(format!("Трей: поток не запустился: {e}")),
            }
        }
    });
}

fn serve(icon: Icon, updates: Receiver<Vec<Entry>>) {
    let online = icon.online.clone();
    let handle = match icon.assume_sni_available(true).spawn() {
        Ok(handle) => handle,
        Err(e) => {
            log(format!("Трей: {e}"));
            online.store(false, Ordering::Release);
            show_if_lost();
            return;
        }
    };
    while let Ok(menu) = updates.recv() {
        handle.update(|icon| icon.menu = menu);
    }
    handle.shutdown().wait();
}

/// Обновить меню, если с прошлого раза изменились плеер, окно или язык.
pub fn sync() {
    TRAY.with(|t| {
        let mut t = t.borrow_mut();
        let Some(t) = t.as_mut() else { return };
        let Some(service) = t.service.as_mut() else { return };
        let menu = entries(&(t.state)());
        if menu != service.sent {
            let _ = service.updates.send(menu.clone());
            service.sent = menu;
        }
    });
}

/// Виден ли значок: включён ли он и есть ли панель с треем.
pub fn ensure_icon() -> bool {
    TRAY.with(|t| t.borrow().as_ref().and_then(|t| t.service.as_ref()).is_some_and(|s| s.online.load(Ordering::Acquire)))
}

/// Панель пропала и не вернулась: спрятанное окно без значка не найти, показываем его.
fn show_if_lost() {
    let _ = slint::invoke_from_event_loop(|| {
        slint::Timer::single_shot(PANEL_WAIT, || {
            let hidden = TRAY.with(|t| t.borrow().as_ref().is_some_and(|t| (t.state)().minimized));
            if hidden && !ensure_icon() {
                dispatch(Event::Show);
            }
        });
    });
}

fn emit(e: Event) {
    let _ = slint::invoke_from_event_loop(move || dispatch(e));
}

fn dispatch(e: Event) {
    let f = TRAY.with(|t| t.borrow().as_ref().map(|t| t.on_event.clone()));
    if let Some(f) = f {
        f(e);
    }
}

#[test]
fn menu_follows_the_player_and_the_window() {
    let state = |minimized, playing, track| MenuState { minimized, playing, can_prev: track, can_next: track };
    let find = |menu: &[Entry], event| {
        menu.iter().find_map(|e| match e {
            Entry::Item(label, enabled, e) if *e == event => Some((label.clone(), *enabled)),
            _ => None,
        }).unwrap()
    };
    let idle = entries(&state(true, false, false));
    assert_eq!(find(&idle, Event::Toggle).0, "Развернуть");
    assert_eq!(find(&idle, Event::PlayPause).0, "Воспроизведение");
    assert!(!find(&idle, Event::Next).1 && !find(&idle, Event::Prev).1);
    let playing = entries(&state(false, true, true));
    assert_eq!(find(&playing, Event::Toggle).0, "Свернуть");
    assert_eq!(find(&playing, Event::PlayPause).0, "Пауза");
    assert!(find(&playing, Event::Next).1 && find(&playing, Event::Prev).1);
    assert_eq!(items(&playing).len(), playing.len());
}
