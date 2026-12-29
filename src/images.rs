//! Обложки: загрузка и декодирование в фоне, кэш в UI-потоке с бюджетом по байтам.
//! Последний запрос обслуживается первым — при прокрутке видимые обложки приходят раньше.

use crate::config::log;
use crate::downloads::{Artwork, FolderCovers};
use crate::stream::Load;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};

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
    file: Option<Artwork>,
    load: Arc<Load>,
}

type Queue = Arc<(Mutex<Vec<Request>>, Condvar)>;
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub(crate) enum ImageTarget {
    Player,
    Fullscreen,
    WaveCover,
    WaveArtist,
    Preview,
    Notice,
    ConcertDate,
    #[cfg(target_os = "macos")]
    NowPlaying,
}

#[derive(Default)]
pub(crate) struct ImageWindow(Cell<(usize, usize)>);

impl ImageWindow {
    pub(crate) fn update(&self, first: i32, last: i32, len: usize) -> Option<(std::ops::Range<usize>, std::ops::Range<usize>)> {
        let start = (first.max(0) as usize).min(len);
        let end = (last.max(0) as usize).clamp(start, len);
        let (a, b) = self.0.replace((start, end));
        ((a, b) != (start, end)).then_some((a..b, start..end))
    }

    fn contains(&self, row: usize) -> bool {
        let (start, end) = self.0.get();
        (start..end).contains(&row)
    }
}

enum Recipient {
    Target(ImageTarget),
    Model(std::rc::Weak<dyn std::any::Any>),
    Visible(std::rc::Weak<ImageWindow>, usize),
    Persistent,
    Page,
    Row(usize),
    Download(usize),
}

impl Recipient {
    fn model<T: 'static>(model: &Rc<T>) -> Self {
        let weak = Rc::downgrade(model);
        Self::Model(weak)
    }

    fn alive(&self) -> bool {
        match self {
            Self::Model(model) => model.strong_count() != 0,
            Self::Visible(view, row) => view.upgrade().is_some_and(|view| view.contains(*row)),
            _ => true,
        }
    }

    fn for_page(cancellable: bool) -> Self {
        if cancellable { Self::Page } else { Self::Persistent }
    }
}

type Waiter = (Recipient, Box<dyn FnOnce(&Image)>);

#[derive(Default)]
struct Group {
    load: Arc<Load>,
    callbacks: Vec<Waiter>,
}

struct Entry {
    image: Image,
    bytes: usize,
    tick: u64,
}

#[derive(Default)]
struct Inner {
    cache: HashMap<Rc<str>, Entry>,
    oldest: BinaryHeap<Reverse<(u64, Rc<str>)>>,
    bytes: usize,
    tick: u64,
    waiting: HashMap<String, Group>,
    targets: HashMap<ImageTarget, String>,
    files: u64,
    missing: HashSet<String>,
    covers: Arc<FolderCovers>,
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

const MAX_PIXELS: u64 = 4096 * 4096;
static ACTIVE_PIXELS: (Mutex<u64>, std::sync::Condvar) = (Mutex::new(0), std::sync::Condvar::new());

struct Pixels(u64);

impl Pixels {
    fn reserve(count: u64) -> Option<Self> {
        if count == 0 || count > MAX_PIXELS {
            return None;
        }
        let (used, available) = &ACTIVE_PIXELS;
        let mut active = used.lock().unwrap();
        while *active + count > MAX_PIXELS {
            active = available.wait(active).unwrap();
        }
        *active += count;
        Some(Self(count))
    }
}

impl Drop for Pixels {
    fn drop(&mut self) {
        let (used, available) = &ACTIVE_PIXELS;
        *used.lock().unwrap() -= self.0;
        available.notify_all();
    }
}

struct Picture {
    image: image::DynamicImage,
    _pixels: Pixels,
}

type SharedPicture = std::sync::OnceLock<Option<Picture>>;

fn picture(bytes: &[u8]) -> Arc<SharedPicture> {
    use sha2::{Digest, Sha256};
    use std::sync::{LazyLock, Weak};
    static LOADING: LazyLock<Mutex<HashMap<[u8; 32], Weak<SharedPicture>>>> = LazyLock::new(Default::default);
    let key: [u8; 32] = Sha256::digest(bytes).into();
    let shared = {
        let mut loading = LOADING.lock().unwrap();
        loading.retain(|_, entry| entry.strong_count() > 0);
        if let Some(value) = loading.get(&key).and_then(Weak::upgrade) {
            value
        } else {
            let value = Arc::new(SharedPicture::new());
            loading.insert(key, Arc::downgrade(&value));
            value
        }
    };
    shared.get_or_init(|| {
        use image::ImageDecoder;
        let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?;
        if !matches!(reader.format(), Some(image::ImageFormat::Png | image::ImageFormat::Jpeg | image::ImageFormat::WebP)) {
            return None;
        }
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(128 << 20);
        reader.limits(limits);
        let decoder = reader.into_decoder().ok()?;
        let (width, height) = decoder.dimensions();
        let pixels = Pixels::reserve(u64::from(width) * u64::from(height))?;
        let image = image::DynamicImage::from_decoder(decoder).ok()?;
        Some(Picture { image, _pixels: pixels })
    });
    shared
}

pub(crate) fn valid_cover(bytes: &[u8]) -> bool {
    picture(bytes).get().is_some_and(Option::is_some)
}

fn decode(bytes: &[u8], px: u32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    if px == 0 { return None; }
    let loaded = picture(bytes);
    let image = &loaded.get()?.as_ref()?.image;
    let img = if image.width() > px || image.height() > px {
        image
            .resize(px, px, image::imageops::FilterType::Triangle)
            .into_rgba8()
    } else if let Some(img) = image.as_rgba8() {
        return Some(SharedPixelBuffer::clone_from_slice(
            img.as_raw(),
            img.width(),
            img.height(),
        ));
    } else {
        image.to_rgba8()
    };
    Some(SharedPixelBuffer::clone_from_slice(img.as_raw(), img.width(), img.height()))
}

impl Request {
    fn read(&self) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
        if self.load.cancelled() { return None; }
        if let Some(file) = &self.file {
            return file.read(|bytes| decode(bytes, self.px));
        }
        let url = self.key.rsplit_once('#')?.0;
        match self.load.image(url, 12 << 20) {
            Ok(bytes) if !self.load.cancelled() => decode(&bytes, self.px),
            Err(error) if !self.load.cancelled() => {
                log(format!("обложка: {error}"));
                None
            }
            _ => None,
        }
    }

    fn finish(self, images: &Images, pixels: Option<SharedPixelBuffer<Rgba8Pixel>>) {
        if !self.load.cancelled() {
            images.done(self.key, pixels);
        }
    }
}

fn worker(queue: Queue) {
    let mut turns=0u8;
    loop {
        let request = {
            let (lock, cv) = &*queue;
            let mut q = lock.lock().unwrap();
            while q.is_empty() {
                q = cv.wait(q).unwrap();
            }
            turns=turns.wrapping_add(1);
            if turns.is_multiple_of(8) { q.remove(0) } else { q.pop().unwrap() }
        };
        let buf = request.read();
        if request.load.cancelled() { continue; }
        let _ = slint::invoke_from_event_loop(move || {
            CURRENT.with(|c| {
                if let Some(images) = c.borrow().as_ref() {
                    request.finish(images, buf);
                }
            })
        });
    }
}

impl Images {
    #[cfg(test)]
    pub(crate) fn isolated() -> Self {
        Self { inner: Default::default(), queue: Default::default(), lite: Default::default() }
    }

    pub fn new(lite: bool) -> Images {
        let queue: Queue = Default::default();
        for i in 0..WORKERS {
            let queue = queue.clone();
            std::thread::Builder::new().name(format!("img{i}")).spawn(move || worker(queue)).expect("img thread");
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

    pub fn replace(
        &self,
        target: ImageTarget,
        url: &str,
        px: u32,
        f: impl FnOnce(&Image) + 'static,
    ) {
        self.enqueue(url, px, Recipient::Target(target), None, f);
    }

    #[cfg(target_os = "macos")]
    pub fn media_cover(&self, track: &crate::api::Track, f: impl FnOnce(&Image) + 'static) {
        self.dismiss(ImageTarget::NowPlaying);
        self.track_for(track, 400, Recipient::Target(ImageTarget::NowPlaying), f);
    }

    pub fn player_cover(
        &self,
        track: &crate::api::Track,
        px: u32,
        large: bool,
        f: impl FnOnce(&Image) + 'static,
    ) {
        let target = if large {
            ImageTarget::Fullscreen
        } else {
            ImageTarget::Player
        };
        if track.local.is_some() || track.cover.is_none() {
            self.dismiss(target);
        }
        self.track_for(track, px, Recipient::Target(target), f);
    }

    pub fn dismiss(&self, target: ImageTarget) {
        let mut inner = self.inner.borrow_mut();
        let Some(key) = inner.targets.remove(&target) else {
            return;
        };
        let Some(group) = inner.waiting.get_mut(&key) else {
            return;
        };
        group
            .callbacks
            .retain(|(r, _)| r.alive() && !matches!(r, Recipient::Target(t) if *t == target));
        if group.callbacks.is_empty() {
            group.load.cancel();
            inner.waiting.remove(&key);
            drop(inner);
            self.queue.0.lock().unwrap().retain(|r| !r.load.cancelled());
        }
    }

    #[cfg(test)]
    pub fn track(&self, track: &crate::api::Track, px: u32, cancellable: bool, f: impl FnOnce(&Image) + 'static) {
        self.track_for(track, px, Recipient::for_page(cancellable), f);
    }

    pub(crate) fn visible(&self, view: &Rc<ImageWindow>, row: usize, url: &str, px: u32, f: impl FnOnce(&Image) + 'static) {
        if view.contains(row) {
            self.enqueue(url, px, Recipient::Visible(Rc::downgrade(view), row), None, f);
        }
    }

    pub(crate) fn prune(&self) {
        self.retain(|_| true);
    }

    pub fn for_model<T: 'static>(&self, model: &Rc<T>, url: &str, px: u32, f: impl FnOnce(&Image) + 'static) {
        self.enqueue(url, px, Recipient::model(model), None, f);
    }

    pub fn track_in<T: 'static>(&self, model: &Rc<T>, track: &crate::api::Track, px: u32, f: impl FnOnce(&Image) + 'static) {
        self.track_for(track, px, Recipient::model(model), f);
    }

    pub fn row(&self, row: usize, url: &str, px: u32, f: impl FnOnce(&Image) + 'static) {
        self.enqueue(url, px, Recipient::Row(row), None, f);
    }

    pub fn download_row(&self, track: &crate::api::Track, px: u32, row: usize, f: impl FnOnce(&Image) + 'static) {
        self.track_for(track, px, Recipient::Download(row), f);
    }

    fn track_for(&self, track: &crate::api::Track, px: u32, recipient: Recipient, f: impl FnOnce(&Image) + 'static) {
        if let Some(path) = track.local.as_ref() {
            let files = self.inner.borrow().files;
            let Some(file) = self.inner.borrow().covers.for_track(track) else { return };
            let key = if track.folder_art_only {
                format!("disk:{files}:album:{:?}", path.parent())
            } else {
                format!("disk:{files}:{}", track.id)
            };
            if !self.inner.borrow().missing.contains(&key) {
                self.enqueue(&key, px, recipient, Some(file), f);
            }
        } else if let Some(url) = track.cover_url(px) {
            self.enqueue(&url, px, recipient, None, f);
        }
    }

    fn request(&self, url: &str, px: u32, cancellable: bool, f: impl FnOnce(&Image) + 'static) {
        self.enqueue(url, px, Recipient::for_page(cancellable), None, f);
    }

    fn enqueue(&self, url: &str, px: u32, recipient: Recipient, file: Option<Artwork>, f: impl FnOnce(&Image) + 'static) {
        if url.trim_start_matches("https://").is_empty() {
            if let Recipient::Target(target) = recipient {
                self.dismiss(target);
            }
            return;
        }
        // Один адрес в разных размерах — разные записи: картинка декодируется точно под место.
        let key = format!("{url}#{px}");
        let url = key.as_str();
        if let Recipient::Target(target) = &recipient {
            let changed = self
                .inner
                .borrow()
                .targets
                .get(target)
                .is_some_and(|old| old != url);
            if changed {
                self.dismiss(*target);
            }
        }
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
        if let Recipient::Target(target) = &recipient {
            inner.targets.insert(*target, key.clone());
        }
        let group = inner.waiting.entry(key.clone()).or_default();
        if let Recipient::Target(target) = &recipient {
            if let Some((_, callback)) = group
                .callbacks
                .iter_mut()
                .find(|(r, _)| matches!(r, Recipient::Target(t) if t == target))
            {
                *callback = Box::new(f);
                return;
            }
        }
        if let Recipient::Row(i) = &recipient {
            if group.callbacks.iter().any(|(r, _)| matches!(r, Recipient::Row(j) if i == j)) {
                return;
            }
        }
        let first = group.callbacks.is_empty();
        let cancellable = !matches!(recipient, Recipient::Persistent | Recipient::Target(_));
        group.callbacks.push((recipient, Box::new(f)));
        let load = group.load.clone();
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
            queue.push(Request { key, px, cancel: cancellable, file, load });
            cv.notify_one();
        } else if !cancellable {
            if let Some(entry)=lock.lock().unwrap().iter_mut().find(|e|e.key==url){entry.cancel=false;}
        }
    }

    pub fn cancel_pending(&self) {
        self.retain(|recipient| {
            matches!(
                recipient,
                Recipient::Persistent | Recipient::Model(_) | Recipient::Target(_)
            )
        });
    }

    pub fn keep_rows(&self, visible: std::ops::Range<usize>) {
        self.retain(|recipient| !matches!(recipient, Recipient::Row(i) if !visible.contains(i)));
    }

    pub fn keep_downloads(&self, visible: std::ops::Range<usize>) {
        self.retain(|recipient| match recipient {
            Recipient::Download(row) => visible.contains(row),
            _ => true,
        });
    }

    pub fn release_models(&self, removed: &[&dyn std::any::Any]) {
        self.retain(|recipient| match recipient {
            Recipient::Model(owner) => !removed.iter().any(|&model| std::ptr::addr_eq(owner.as_ptr(), model)),
            _ => true,
        });
    }

    fn retain(&self, keep: impl Fn(&Recipient) -> bool) {
        self.inner.borrow_mut().waiting.retain(|_, group| {
            group.callbacks.retain(|(recipient, _)| recipient.alive() && keep(recipient));
            if group.callbacks.is_empty() {
                group.load.cancel();
                return false;
            }
            true
        });
        self.queue.0.lock().unwrap().retain(|r| !r.load.cancelled());
    }

    pub fn set_library(&self, catalog: &crate::downloads::Catalog) {
        if !catalog.retains_artwork {
            self.refresh_files();
        }
        self.inner.borrow_mut().covers = catalog.covers.clone();
    }

    fn refresh_files(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.files = inner.files.wrapping_add(1);
        inner.missing.clear();
        inner.waiting.retain(|key, group| {
            if key.starts_with("disk:") {
                group.load.cancel();
                return false;
            }
            true
        });
        self.queue.0.lock().unwrap().retain(|r| !r.load.cancelled());
        inner.cache.retain(|key, _| !key.starts_with("disk:"));
        inner
            .oldest
            .retain(|Reverse((_, key))| !key.starts_with("disk:"));
        inner.bytes = inner.cache.values().map(|item| item.bytes).sum();
    }

    pub fn end_session(&self) {
        self.retain(|_| false);
        self.inner.borrow_mut().targets.clear();
        self.clear();
    }

    pub fn clear(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.cache.clear();
        inner.oldest.clear();
        inner.missing.clear();
        inner.bytes = 0;
    }

    /// Ушли со страницы: выкинуть самые старые обложки сверх `TRIMMED`.
    pub fn trim(&self) {
        self.release_models(&[]);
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
        while inner.bytes > limit && !inner.cache.is_empty() {
            let mut first = inner.oldest.peek_mut().unwrap();
            let Reverse((age, key)) = &mut *first;
            let tick = inner.cache[key.as_ref()].tick;
            if *age != tick {
                *age = tick;
                continue;
            }
            let entry = inner.cache.remove(key.as_ref()).unwrap();
            inner.bytes -= entry.bytes;
            std::collections::binary_heap::PeekMut::pop(first);
        }
    }

    fn done(&self, url: String, buf: Option<SharedPixelBuffer<Rgba8Pixel>>) {
        let mut inner = self.inner.borrow_mut();
        let Some(Group { callbacks: waiters, .. }) = inner.waiting.remove(&url) else { return };
        for (recipient, _) in &waiters {
            if let Recipient::Target(target) = recipient {
                inner.targets.remove(target);
            }
        }
        if waiters.is_empty() {
            return;
        }
        let Some(buf) = buf else {
            if url.starts_with("disk:") && inner.missing.len() < 2048 {
                if let Some((key, _)) = url.rsplit_once('#') {
                    inner.missing.insert(key.to_owned());
                }
            }
            return;
        };
        let bytes = buf.as_bytes().len();
        let image = Image::from_rgba8(buf);
        inner.tick += 1;
        let tick = inner.tick;
        let limit = BUDGET[self.lite.get() as usize];
        let bytes = bytes.max(url.len()).max(1024);
        if bytes <= limit {
            inner.bytes += bytes;
            let key: Rc<str> = url.into();
            if let Some(old) = inner.cache.insert(
                key.clone(),
                Entry {
                    image: image.clone(),
                    bytes,
                    tick,
                },
            ) {
                inner.bytes -= old.bytes;
            } else {
                inner.oldest.push(Reverse((tick, key)));
            }
            Self::evict(&mut inner, limit);
        }
        drop(inner);
        for (recipient, w) in waiters {
            if recipient.alive() { w(&image); }
        }
    }
}

#[test]
fn artwork_eviction_follows_recent_reads_of_mixed_sizes_and_releases_the_index() {
    let images = Images::isolated();
    let mut order = std::collections::VecDeque::new();
    let mut total = 0usize;
    for i in 0..800usize {
        let n = (i * 17 + i / 5) % 41;
        let side = if n % 4 == 0 { 24 } else { 12 };
        let url = format!("cover-{n}");
        let key = format!("{url}#{side}");
        let cost = (side as usize * side as usize * 4).max(1024);
        let got = Rc::new(Cell::new(false));
        let flag = got.clone();
        images.get(&url, side, move |img| {
            assert_eq!(img.size().width, side);
            flag.set(true);
        });
        if let Some(at) = order.iter().position(|(id, _)| id == &key) {
            assert!(got.get());
            order.remove(at);
        } else {
            assert!(!got.get());
            let job = images.queue.0.lock().unwrap().pop().unwrap();
            job.finish(&images, Some(SharedPixelBuffer::new(side, side)));
            assert!(got.get());
            total += cost;
        }
        order.push_back((key, cost));
        let limit = if i % 17 == 0 { 8 << 10 } else { 28 << 10 };
        while total > limit {
            total -= order.pop_front().unwrap().1;
        }
        let mut inner = images.inner.borrow_mut();
        Images::evict(&mut inner, limit);
        assert_eq!(inner.bytes, total);
        assert_eq!(inner.oldest.len(), order.len());
        assert_eq!(inner.cache.len(), order.len());
        assert!(order
            .iter()
            .all(|(id, _)| inner.cache.contains_key(id.as_str())));
    }
    images.clear();
    let inner = images.inner.borrow();
    assert!(inner.oldest.is_empty() && inner.cache.is_empty());
    assert_eq!(inner.bytes, 0);
}

#[test]
fn tiny_covers_do_not_make_the_cache_unbounded() {
    let images = Images::isolated();
    for i in 0..512 {
        images.get(&format!("small-{i}"), 1, |_| {});
    }
    images.paint_pending();
    let mut inner = images.inner.borrow_mut();
    Images::evict(&mut inner, 32 << 10);
    assert_eq!(inner.cache.len(), 32);
    assert_eq!(inner.oldest.len(), 32);
}

#[test]
fn leaving_a_page_releases_inflight_artwork_and_allows_the_same_url_again() {
    use std::io::{BufRead, Read, Write};
    use std::time::Duration;
    use std::{net::TcpListener, sync::mpsc};
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/cover", server.local_addr().unwrap());
    let images = Images { inner: Default::default(), queue: Default::default(), lite: Default::default() };
    let (ready, seen) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let (mut client, _) = server.accept().unwrap();
        client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        for header in std::io::BufReader::new(&mut client).lines() {
            let header = header.unwrap();
            assert!(!header.to_ascii_lowercase().starts_with("authorization:"));
            if header.is_empty() { break; }
        }
        client.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8192\r\nConnection: close\r\n\r\n1234").unwrap();
        ready.send(()).unwrap();
        client.read(&mut [0u8])
    });
    let pop = || images.queue.0.lock().unwrap().pop().unwrap();
    images.get_cancellable(&url, 96, |_| panic!("old cover"));
    let first = pop();
    let reader = std::thread::spawn(move || {
        assert!(first.read().is_none());
        first
    });
    seen.recv_timeout(Duration::from_secs(4)).unwrap();
    images.cancel_pending();
    let got = Rc::new(Cell::new(false));
    let done = got.clone();
    images.get(&url, 96, move |_| done.set(true));
    let closed = worker.join().unwrap();
    let obsolete = reader.join().unwrap();
    match closed {
        Ok(0) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("cover socket is still active: {other:?}"),
    }
    let next = pop();
    assert_eq!(obsolete.key, next.key);
    obsolete.finish(&images, Some(SharedPixelBuffer::new(48, 48)));
    assert!(!got.get());
    next.finish(&images, Some(SharedPixelBuffer::new(96, 96)));
    assert!(got.get());
}

#[test]
fn cover_pixels_preserve_transparency_and_resize_without_enlarging() {
    let source = image::RgbaImage::from_fn(81, 57, |x, y| {
        image::Rgba([x as u8, y as u8, 17, ((x * 5 + y * 3) % 256) as u8])
    });
    let mut buffer = std::io::Cursor::new(Vec::new());
    source
        .write_to(&mut buffer, image::ImageFormat::Png)
        .unwrap();
    let data = buffer.into_inner();
    for px in [81, 1024] {
        let cover = decode(&data, px).unwrap();
        assert_eq!((cover.width(), cover.height()), (81, 57));
        assert_eq!(cover.as_bytes(), source.as_raw());
    }
    let resized = decode(&data, 25).unwrap();
    let expected = image::DynamicImage::ImageRgba8(source).resize(
        25,
        25,
        image::imageops::FilterType::Triangle,
    );
    assert_eq!(resized.as_bytes(), expected.as_bytes());
}

#[test]
fn simultaneous_sizes_share_only_live_decoded_pixels() {
    let mut buffer = std::io::Cursor::new(Vec::new());
    image::RgbImage::new(322, 184).write_to(&mut buffer, image::ImageFormat::Png).unwrap();
    let data = buffer.into_inner();
    let reference = picture(&data);
    assert!(reference.get().unwrap().is_some());
    std::thread::scope(|scope| {
        for size in [48, 96, 188, 512] {
            let (bytes, live) = (&data, &reference);
            scope.spawn(move || {
                let other = picture(bytes);
                assert!(Arc::ptr_eq(&other, live));
                assert_eq!(decode(bytes, size).unwrap().width(), size.min(322));
            });
        }
    });
    let released = Arc::downgrade(&reference);
    drop(reference);
    assert!(released.upgrade().is_none());
    assert!(Pixels::reserve(MAX_PIXELS + 1).is_none());
    assert!(Pixels::reserve(0).is_none());
}

#[test]
fn scrolling_keeps_only_visible_download_rows_without_interrupting_the_player() {
    let images = Images { inner: Default::default(), queue: Default::default(), lite: Default::default() };
    let track = |i| crate::api::Track::on_device(format!("library/{i}.mp3").into(), format!("Track {i}"), "Artist".into());
    let pending = Rc::new(RefCell::new(Vec::new()));
    let player = pending.clone();
    images.track(&track(0), 40, false, move |_| player.borrow_mut().push(0));
    for first in (0..4000).step_by(8) {
        for row in first..first + 8 {
            let out = pending.clone();
            images.download_row(&track(row % 10), 40, row, move |_| out.borrow_mut().push(row));
        }
        images.keep_downloads(first..first + 8);
        let inner = images.inner.borrow();
        assert_eq!(inner.waiting.values().map(|g| g.callbacks.len()).sum::<usize>(), 9);
        assert!(images.queue.0.lock().unwrap().len() <= 9);
    }
    let queue = std::mem::take(&mut *images.queue.0.lock().unwrap());
    for r in queue {
        r.finish(&images, Some(SharedPixelBuffer::new(40, 40)));
    }
    let mut seen = pending.take();
    seen.sort_unstable();
    assert_eq!(seen, std::iter::once(0).chain(3992..4000).collect::<Vec<_>>());
    assert!(images.inner.borrow().waiting.is_empty());
}

#[test]
fn one_folder_cover_is_shared_by_the_album_at_each_size() {
    let dir = tempfile::tempdir().unwrap();
    let mut frame = vec![0u8; 417];
    frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0]);
    for i in 1..=8 {
        std::fs::write(dir.path().join(format!("{i}.mp3")), frame.repeat(20)).unwrap();
    }
    let cover = image::RgbImage::from_pixel(20, 20, image::Rgb([7, 81, 3]));
    cover.save(dir.path().join("Folder.PNG")).unwrap();
    std::fs::write(dir.path().join("cover.jpg"), [0xff, 0xd8, 0xff]).unwrap();
    let catalog = crate::downloads::Catalog::scan(
        dir.path().to_owned(), &Default::default(), &Default::default(), |_, _| {},
    ).unwrap();
    assert_eq!(catalog.tracks.len(), 8);
    let images = Images { inner: Default::default(), queue: Default::default(), lite: Default::default() };
    images.set_library(&catalog);
    let received = Rc::new(Cell::new(0));
    for track in &*catalog.tracks {
        for size in [40, 100] {
            let count = received.clone();
            images.track(track, size, true, move |_| count.set(count.get() + 1));
        }
    }
    let requests = std::mem::take(&mut *images.queue.0.lock().unwrap());
    assert_eq!(requests.len(), 2);
    for request in requests {
        let buf = request.file.unwrap().read(|b| decode(b, request.px)).unwrap();
        assert_eq!(&buf.as_bytes()[..4], &[7, 81, 3, 255]);
        images.done(request.key, Some(buf));
    }
    assert_eq!(received.get(), 16);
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
    assert_eq!(images.inner.borrow().waiting[&new].callbacks.len(), 1);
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
fn replacing_a_file_cover_rejects_late_results_even_for_the_player() {
    let images = Images { inner: Default::default(), queue: Default::default(), lite: Default::default() };
    let t = crate::api::Track::on_device("library/test.mp3".into(), "Test".into(), "Artist".into());
    let shown = Rc::new(Cell::new(0));
    let request = |revision| {
        let target = shown.clone();
        images.track(&t, 96, false, move |_| target.set(revision));
        images.queue.0.lock().unwrap().pop().unwrap()
    };
    let old = request(1);
    images.refresh_files();
    let new = request(2);
    new.finish(&images, Some(SharedPixelBuffer::new(96, 96)));
    assert_eq!(shown.get(), 2);
    old.finish(&images, Some(SharedPixelBuffer::new(96, 96)));
    assert_eq!(shown.get(), 2);
    assert!(images.inner.borrow().waiting.is_empty());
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
        assert_eq!(a.inner.borrow().waiting["cover#80"].callbacks.len(),1);
        assert!(!a.inner.borrow().waiting.contains_key("old#80"));
    }
}

#[test]
fn replacing_search_models_keeps_shared_artwork_for_the_player() {
    let images = Images::isolated();
    let first = Rc::new(1usize);
    let next = Rc::new(2usize);
    for url in ["a", "b", "shared"] {
        images.for_model(&first, url, 40, |_| panic!());
    }
    images.for_model(&next, "b", 40, |_| {});
    images.get("shared", 40, |_| {});
    images.release_models(&[first.as_ref()]);
    let pending = || {
        let inner = images.inner.borrow();
        let mut keys = inner.waiting.iter().map(|(k, group)| (k.clone(), group.callbacks.len())).collect::<Vec<_>>();
        keys.sort();
        keys
    };
    assert_eq!(pending(), vec![("b#40".into(), 1), ("shared#40".into(), 1)]);
    assert_eq!(images.queue.0.lock().unwrap().len(), 2);
    drop(next);
    images.trim();
    assert_eq!(pending(), vec![("shared#40".into(), 1)]);
    assert_eq!(images.queue.0.lock().unwrap().len(), 1);
}

#[test]
fn visible_cover_jobs_ignore_stale_rows_when_the_same_image_is_requested_again() {
    let images = Images::isolated();
    let pane = Rc::new(ImageWindow::default());
    let other = Rc::new(ImageWindow::default());
    let painted = Rc::new(RefCell::new(Vec::new()));
    let ask = |pane, row, url: &str| {
        let painted = painted.clone();
        images.visible(pane, row, url, 40, move |_| painted.borrow_mut().push(row));
    };
    pane.update(-5, 8, 24);
    other.update(6, 9, 12);
    ask(&pane, 2, "stale");
    ask(&pane, 6, "shared");
    ask(&other, 7, "shared");
    ask(&pane, 8, "hidden");
    let work = std::mem::take(&mut *images.queue.0.lock().unwrap());
    assert_eq!(work.len(), 2);
    pane.update(8, 16, 24);
    images.prune();
    ask(&pane, 9, "stale");
    for task in work {
        task.finish(&images, Some(SharedPixelBuffer::new(1, 1)));
    }
    assert_eq!(*painted.borrow(), vec![7]);
    images.paint_pending();
    assert_eq!(*painted.borrow(), vec![7, 9]);
    ask(&pane, 15, "closed");
    drop(pane);
    images.paint_pending();
    assert_eq!(*painted.borrow(), vec![7, 9]);
    assert!(images.inner.borrow().waiting.is_empty());
}

#[test]
fn scrolling_keeps_overlapping_requests_and_delivers_each_visible_cover_once() {
    let images=Images::isolated();
    let painted=Rc::new(RefCell::new(Vec::new()));
    let add=|i:usize| {
        let sink=painted.clone();
        let url=format!("cover{}", i/2);
        images.row(i,&url,40,move |_| sink.borrow_mut().push(i));
    };
    let player=painted.clone();
    images.get("cover0",40,move |_| player.borrow_mut().push(0));
    for start in 0..501 {
        let visible=start..start+20;
        images.keep_rows(visible.clone());
        for i in visible { add(i); }
        let inner=images.inner.borrow();
        assert_eq!(inner.waiting.values().map(|p|p.callbacks.len()).sum::<usize>(),21);
    }
    let work=std::mem::take(&mut *images.queue.0.lock().unwrap());
    assert_eq!(work.len(),11);
    for task in work { task.finish(&images, Some(SharedPixelBuffer::new(40,40))); }
    let mut actual=painted.borrow_mut();
    actual.sort_unstable();
    assert_eq!(*actual,std::iter::once(0).chain(500..520).collect::<Vec<_>>());
    assert!(images.inner.borrow().waiting.is_empty());
}

#[cfg(test)]
impl Images {
    pub(crate) fn paint_pending(&self) {
        let work=std::mem::take(&mut *self.queue.0.lock().unwrap());
        for task in work {
            task.finish(self, Some(SharedPixelBuffer::new(1,1)));
        }
    }
}

#[test]
fn replacing_artwork_preserves_shared_requests_and_only_updates_the_visible_targets() {
    let images = Images::isolated();
    let events = Rc::new(RefCell::new(Vec::new()));
    let ask = |place, url: &str, value: u32| {
        let events = events.clone();
        images.replace(place, url, 40, move |_| events.borrow_mut().push(value));
    };
    ask(ImageTarget::Preview, "shared", 1);
    ask(ImageTarget::Player, "shared", 2);
    let first = images.queue.0.lock().unwrap().pop().unwrap();
    ask(ImageTarget::Preview, "new", 3);
    let second = images.queue.0.lock().unwrap().pop().unwrap();
    for i in 4..204 {
        ask(ImageTarget::Preview, "new", i);
        ask(ImageTarget::Notice, &format!("notice-{i}"), i);
        ask(ImageTarget::Fullscreen, &format!("large-{i}"), i);
        assert_eq!(images.queue.0.lock().unwrap().len(), 2);
        let inner = images.inner.borrow();
        assert_eq!(inner.waiting.len(), 4);
        assert_eq!(inner.waiting["new#40"].callbacks.len(), 1);
        assert_eq!(inner.targets.len(), 4);
    }
    images.dismiss(ImageTarget::Fullscreen);
    images.dismiss(ImageTarget::Notice);
    images.cancel_pending();
    assert!(images.queue.0.lock().unwrap().is_empty());
    second.finish(&images, Some(SharedPixelBuffer::new(40, 40)));
    first.finish(&images, Some(SharedPixelBuffer::new(40, 40)));
    assert_eq!(*events.borrow(), vec![203, 2]);
    assert!(images.inner.borrow().targets.is_empty());
    ask(ImageTarget::Preview, "never", 204);
    let stale = images.queue.0.lock().unwrap().pop().unwrap();
    ask(ImageTarget::Preview, "shared", 205);
    stale.finish(&images, Some(SharedPixelBuffer::new(40, 40)));
    assert_eq!(*events.borrow(), vec![203, 2, 205]);
    assert!(images.inner.borrow().waiting.is_empty());
}
