//! Обложки: загрузка и декодирование в фоне, кэш в UI-потоке с бюджетом по байтам.
//! Последний запрос обслуживается первым — при прокрутке видимые обложки приходят раньше.

use crate::config::log;
use reqwest::blocking::Client;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Бюджет кэша и размер, до которого он ужимается после ухода со страницы.
/// В лёгком режиме вдвое меньше: обложки чаще качаются заново, зато памяти меньше.
const BUDGET: [usize; 2] = [16 << 20, 8 << 20];
const TRIMMED: [usize; 2] = [10 << 20, 4 << 20];
const WORKERS: usize = 4;

/// (адрес, размер, можно отменить при уходе со страницы)
struct Request {
    key: String,
    px: u32,
    cancel: bool,
    file: Option<Arc<std::path::PathBuf>>,
}

type Queue = Arc<(Mutex<Vec<Request>>, Condvar)>;
type Waiter = (bool, Box<dyn FnOnce(&Image)>);

struct Entry {
    image: Image,
    bytes: usize,
    tick: u64,
}

#[derive(Default)]
struct Inner {
    cache: HashMap<String, Entry>,
    bytes: usize,
    tick: u64,
    waiting: HashMap<String, Vec<Waiter>>,
    files: u64,
    missing: HashSet<String>,
}

#[derive(Clone)]
pub struct Images {
    inner: Rc<RefCell<Inner>>,
    queue: Queue,
    lite: Rc<Cell<bool>>,
}

thread_local! {
    static CURRENT: RefCell<Option<Images>> = const { RefCell::new(None) };
}

fn decode(bytes: &[u8], px: u32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let (width,height)=image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?.into_dimensions().ok()?;
    if px==0 || width==0 || height==0 || u64::from(width)*u64::from(height)>16_777_216 {return None;}
    let img=image::load_from_memory(bytes).ok()?;
    let img=if width>px || height>px {img.resize(px,px,image::imageops::FilterType::Triangle)}else{img};
    let img=img.into_rgba8();
    Some(SharedPixelBuffer::clone_from_slice(img.as_raw(), img.width(), img.height()))
}

fn worker(http: Client, queue: Queue) {
    let mut turns=0u8;
    loop {
        let Request { key: url, px, file, .. } = {
            let (lock, cv) = &*queue;
            let mut q = lock.lock().unwrap();
            while q.is_empty() {
                q = cv.wait(q).unwrap();
            }
            turns=turns.wrapping_add(1);
            if turns.is_multiple_of(8) { q.remove(0) } else { q.pop().unwrap() }
        };
        let buf = match file {
            Some(path) => crate::downloads::artwork(&path).and_then(|bytes| decode(&bytes, px)),
            None => fetch_cover(&http, &url, px),
        };
        let _ = slint::invoke_from_event_loop(move || {
            CURRENT.with(|c| {
                if let Some(images) = c.borrow().as_ref() {
                    images.done(url, buf);
                }
            })
        });
    }
}

fn fetch_cover(http: &Client, url: &str, px: u32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let src = url.rsplit_once('#').map_or(url, |(u, _)| u);
    http
            .get(src)
            .send()
            .and_then(|r| r.error_for_status())
            .map_err(|e| log(format!("обложка {url}: {}", crate::config::chain(&e))))
            .ok()
            .and_then(|r|{
                use std::io::Read;
                const CAP:u64=12<<20;
                if r.content_length().is_some_and(|n|n>CAP){return None;}
                let mut bytes=Vec::new();
                r.take(CAP+1).read_to_end(&mut bytes).ok()?;
                if bytes.len() as u64>CAP{return None;}
                decode(&bytes,px)
            })
}

impl Images {
    pub fn new(lite: bool) -> Images {
        let http = Client::builder().timeout(Duration::from_secs(30)).build().expect("http client");
        let queue: Queue = Default::default();
        for i in 0..WORKERS {
            let (http, queue) = (http.clone(), queue.clone());
            std::thread::Builder::new().name(format!("img{i}")).spawn(move || worker(http, queue)).expect("img thread");
        }
        let images = Images { inner: Default::default(), queue, lite: Rc::new(Cell::new(lite)) };
        CURRENT.with(|c| *c.borrow_mut() = Some(images.clone()));
        images
    }

    /// `px` — сторона в физических пикселях. Колбэк вызывается сразу, если картинка уже в кэше.
    pub fn get(&self, url: &str, px: u32, f: impl FnOnce(&Image) + 'static) {
        self.request(url, px, false, f)
    }

    /// То же, но запрос снимается `cancel_pending`, если до него не дошла очередь.
    pub fn get_cancellable(&self, url: &str, px: u32, f: impl FnOnce(&Image) + 'static) {
        self.request(url, px, true, f)
    }

    pub fn track(&self, track: &crate::api::Track, px: u32, cancellable: bool, f: impl FnOnce(&Image) + 'static) {
        if let Some(path) = track.local.as_ref() {
            let files = self.inner.borrow().files;
            let key = format!("disk:{files}:{}", track.id);
            if !self.inner.borrow().missing.contains(&key) {
                self.enqueue(&key, px, cancellable, Some(path.clone()), f);
            }
        } else if let Some(url) = track.cover_url(px) {
            self.request(&url, px, cancellable, f);
        }
    }

    fn request(&self, url: &str, px: u32, cancellable: bool, f: impl FnOnce(&Image) + 'static) {
        self.enqueue(url, px, cancellable, None, f);
    }

    fn enqueue(&self, url: &str, px: u32, cancellable: bool, file: Option<Arc<std::path::PathBuf>>, f: impl FnOnce(&Image) + 'static) {
        if url.trim_start_matches("https://").is_empty() {
            return;
        }
        // Один адрес в разных размерах — разные записи: картинка декодируется точно под место.
        let key = format!("{url}#{px}");
        let url = key.as_str();
        let mut inner = self.inner.borrow_mut();
        inner.tick += 1;
        let tick = inner.tick;
        if let Some(e) = inner.cache.get_mut(url) {
            e.tick = tick;
            let image = e.image.clone();
            drop(inner);
            f(&image);
            return;
        }
        let first = !inner.waiting.contains_key(url);
        inner.waiting.entry(url.to_string()).or_default().push((cancellable,Box::new(f)));
        drop(inner);
        let (lock,cv)=&*self.queue;
        if first {
            let mut queue=lock.lock().unwrap();
            if queue.len()>=1024 {
                if let Some(idx)=queue.iter().position(|v|v.cancel) {
                    let dropped=queue.remove(idx);
                    self.inner.borrow_mut().waiting.remove(&dropped.key);
                } else if cancellable {
                    self.inner.borrow_mut().waiting.remove(url);
                    return;
                }
            }
            queue.push(Request { key: url.to_string(), px, cancel: cancellable, file });
            cv.notify_one();
        } else if !cancellable {
            if let Some(entry)=lock.lock().unwrap().iter_mut().find(|e|e.key==url){entry.cancel=false;}
        }
    }

    /// Убрать из очереди отменяемые запросы, которые ещё не начали качать (ушли со страницы).
    pub fn cancel_pending(&self) {
        let (lock, _) = &*self.queue;
        let mut q = lock.lock().unwrap();
        let dropped: Vec<String> = q.iter().filter(|e| e.cancel).map(|e| e.key.clone()).collect();
        q.retain(|e| !e.cancel);
        drop(q);
        let mut inner = self.inner.borrow_mut();
        for group in inner.waiting.values_mut(){group.retain(|(cancel,_)| !cancel);}
        for u in dropped {
            inner.waiting.remove(&u);
        }
    }

    pub fn refresh_files(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.files = inner.files.wrapping_add(1);
        inner.missing.clear();
        inner.cache.retain(|key, _| !key.starts_with("disk:"));
        inner.bytes = inner.cache.values().map(|item| item.bytes).sum();
    }

    pub fn clear(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.cache.clear();
        inner.missing.clear();
        inner.bytes = 0;
    }

    /// Ушли со страницы: выкинуть самые старые обложки сверх `TRIMMED`.
    pub fn trim(&self) {
        let mut inner = self.inner.borrow_mut();
        Self::evict(&mut inner, TRIMMED[self.lite.get() as usize]);
    }

    /// Сменился режим работы: в лёгком кэш сразу ужимается до его бюджета.
    pub fn set_lite(&self, lite: bool) {
        self.lite.set(lite);
        let mut inner = self.inner.borrow_mut();
        Self::evict(&mut inner, BUDGET[lite as usize]);
    }

    fn evict(inner: &mut Inner, limit: usize) {
        while inner.bytes > limit && inner.cache.len() > 1 {
            let oldest = inner.cache.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()).unwrap();
            let e = inner.cache.remove(&oldest).unwrap();
            inner.bytes -= e.bytes;
        }
    }

    fn done(&self, url: String, buf: Option<SharedPixelBuffer<Rgba8Pixel>>) {
        let mut inner = self.inner.borrow_mut();
        let Some(waiters) = inner.waiting.remove(&url) else { return };
        if waiters.is_empty() {
            return;
        }
        let disk = url.strip_prefix("disk:");
        let current = disk.is_none_or(|key| key.split_once(':').and_then(|(v, _)| v.parse::<u64>().ok()) == Some(inner.files));
        let Some(buf) = buf else {
            if current && disk.is_some() && inner.missing.len() < 2048 {
                if let Some((key, _)) = url.rsplit_once('#') {
                    inner.missing.insert(key.to_owned());
                }
            }
            return;
        };
        let bytes = buf.as_bytes().len();
        let image = Image::from_rgba8(buf);
        if !current {
            drop(inner);
            for (cancel, receive) in waiters {
                if !cancel {
                    receive(&image);
                }
            }
            return;
        }
        inner.tick += 1;
        let tick = inner.tick;
        inner.bytes += bytes;
        if let Some(old) = inner.cache.insert(url, Entry { image: image.clone(), bytes, tick }) {
            inner.bytes -= old.bytes;
        }
        Self::evict(&mut inner, BUDGET[self.lite.get() as usize]);
        drop(inner);
        for (_,w) in waiters {
            w(&image);
        }
    }
}

#[test]
fn refreshing_disk_artwork_preserves_online_covers_and_rejects_stale_bytes() {
    let images = Images { inner: Default::default(), queue: Default::default(), lite: Default::default() };
    let t = crate::api::Track::on_device("library/test.mp3".into(), "Test".into(), "Artist".into());
    images.track(&t, 40, true, |_| panic!("cancelled consumer called"));
    let old = images.queue.0.lock().unwrap().pop().unwrap().key;
    images.cancel_pending();
    images.refresh_files();
    images.track(&t, 40, true, |_| {});
    let new = images.queue.0.lock().unwrap().pop().unwrap().key;
    assert_ne!(old, new);
    images.done(old, Some(SharedPixelBuffer::new(40, 40)));
    assert!(images.inner.borrow().cache.is_empty());
    assert_eq!(images.inner.borrow().waiting[&new].len(), 1);
    images.done(new, Some(SharedPixelBuffer::new(40, 40)));
    images.get("cover", 30, |_| {});
    images.done("cover#30".into(), Some(SharedPixelBuffer::new(30, 30)));
    assert_eq!(images.inner.borrow().bytes, 4 * (40 * 40 + 30 * 30));
    images.refresh_files();
    let inner = images.inner.borrow();
    assert_eq!(inner.cache.len(), 1);
    assert!(inner.cache.contains_key("cover#30"));
    assert_eq!(inner.bytes, 4 * 30 * 30);
}

#[test]
fn missing_file_art_is_probed_once_per_revision_without_hiding_network_retries() {
    let images = Images { inner: Default::default(), queue: Default::default(), lite: Default::default() };
    let t = crate::api::Track::on_device("library/test.mp3".into(), "Test".into(), "Artist".into());
    let pop = || images.queue.0.lock().unwrap().pop().unwrap().key;
    images.track(&t, 40, true, |_| {});
    images.done(pop(), None);
    for px in [40, 80, 120] {
        images.track(&t, px, true, |_| {});
    }
    assert!(images.queue.0.lock().unwrap().is_empty());
    for _ in 0..2 {
        images.get("cover", 80, |_| {});
        images.done(pop(), None);
    }
    images.refresh_files();
    images.track(&t, 80, true, |_| panic!("obsolete file"));
    let old = pop();
    images.refresh_files();
    images.done(old, Some(SharedPixelBuffer::new(80, 80)));
    assert!(images.inner.borrow().cache.is_empty());
    images.track(&t, 40, true, |_| {});
    images.done(pop(), Some(SharedPixelBuffer::new(40, 40)));
    assert_eq!(images.inner.borrow().cache.len(), 1);
}

#[test]
fn shared_cover_keeps_persistent_subscribers_in_either_order(){
    for first in [true,false] {
        let a=Images{inner:Default::default(),queue:Default::default(),lite:Default::default()};
        a.request("cover",80,first,|_|{});
        a.request("cover",80,!first,|_|{});
        a.get_cancellable("old",80,|_|{});
        a.cancel_pending();
        assert_eq!(a.queue.0.lock().unwrap().len(),1);
        assert_eq!(a.inner.borrow().waiting["cover#80"].len(),1);
        assert!(!a.inner.borrow().waiting.contains_key("old#80"));
    }
}
