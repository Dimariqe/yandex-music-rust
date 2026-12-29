//! Данные страниц: грузятся в фоне по ключу, пока грузятся свежие — показываются старые.

use crate::api::{Album, Api, Artist, ArtistFull, Collection, Lyrics, Playlist, Res, Search, SearchLanding, Track};
use crate::config::log;
use crate::player::ListKind;
use crate::stream::Load;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Clone)]
pub struct ListData {
    pub kind: ListKind,
    pub title: String,
    pub covers: Vec<String>,
    pub tracks: Arc<[Track]>,
    pub familiar_albums: Vec<crate::api::Card>,
    pub playlist: Option<Playlist>,
    pub album: Option<Album>,
    /// Полный список «Популярных треков» исполнителя.
    pub artist: Option<Artist>,
}

pub enum Data {
    Search(Search),
    Artist(ArtistFull),
    SearchLanding(SearchLanding),
    SearchSuggestions(Vec<String>),
    List(ListData),
    Playlists(Vec<Playlist>),
    Lyrics(Lyrics),
    Collection(Collection),
    Skeleton(crate::landing::Skeleton),
    Block(crate::landing::LBlock),
    History(Vec<crate::history::Day>),
}

struct Slot {
    request: Option<Arc<Load>>,
    lyrics_track: Option<Track>,
    data: Option<Result<Arc<Data>, String>>,
    loading: bool,
    refresh_again: bool,
    idle: bool,
    at: Instant,
}

type Work = Box<dyn FnOnce() + Send>;
type PlaylistJob = Box<dyn FnOnce(&Net) + Send>;
type PlaylistJobs = Arc<Mutex<HashMap<String, std::collections::VecDeque<PlaylistJob>>>>;

fn pool(n:usize)->std::sync::mpsc::Sender<Work>{
    let (send, receive) = std::sync::mpsc::channel::<Work>();
    let receive = Arc::new(Mutex::new(receive));
    for _ in 0..n {
        let receive=receive.clone();
        std::thread::spawn(move||loop{
            let job=receive.lock().unwrap().recv();
            match job { Ok(run)=>run(),Err(_)=>break }
        });
    }
    send
}

pub(crate) fn background(task: impl FnOnce()+Send+'static){
    static POOL:std::sync::LazyLock<std::sync::mpsc::Sender<Work>>=std::sync::LazyLock::new(||pool(5));
    let _=POOL.send(Box::new(task));
}

pub(crate) fn library(task: impl FnOnce() + Send + 'static) {
    static POOL: std::sync::LazyLock<std::sync::mpsc::Sender<Work>> =
        std::sync::LazyLock::new(|| pool(2));
    let _ = POOL.send(Box::new(task));
}

pub(crate) fn interactive(task:impl FnOnce()+Send+'static){
    static POOL:std::sync::LazyLock<std::sync::mpsc::Sender<Work>>=std::sync::LazyLock::new(||pool(2));
    let _=POOL.send(Box::new(task));
}

pub(crate) fn transfer(task: impl FnOnce() + Send + 'static) {
    static POOL: std::sync::LazyLock<std::sync::mpsc::Sender<Work>> = std::sync::LazyLock::new(|| pool(2));
    let _ = POOL.send(Box::new(task));
}

pub(crate) fn playback(task:impl FnOnce()+Send+'static){
    static POOL:std::sync::LazyLock<std::sync::mpsc::Sender<Work>>=std::sync::LazyLock::new(||pool(3));
    let _=POOL.send(Box::new(task));
}

type Store = Arc<Mutex<HashMap<String, Slot>>>;

fn trim_store(store: &mut HashMap<String, Slot>, current: &str, limit: usize) {
    let count = |slot: &Slot| match slot.data.as_ref().and_then(|d| d.as_ref().ok()).map(Arc::as_ref) {
        Some(Data::List(list)) => list.tracks.len(),
        _ => 0,
    };
    let mut tracks = store.values().map(count).sum::<usize>();
    while store.len() > 80 || tracks > limit {
        let oldest = store.iter()
            .filter(|(k, slot)| k.as_str() != current && !slot.loading && (store.len() > 80 || count(slot) > 0))
            .min_by_key(|(_, slot)| slot.at).map(|(key, _)| key.clone());
        let Some(key) = oldest else { break };
        if let Some(slot) = store.remove(&key) { tracks -= count(&slot); }
    }
}
pub type Toast = Arc<Mutex<Option<(String, Instant)>>>;
pub type Notify = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct Net {
    pub api: Api,
    pub uid: String,
    store: Store,
    playlist_jobs: PlaylistJobs,
    notify: Notify,
    pub toast: Toast,
}

fn plural(n: u64, one: &str, few: &str, many: &str) -> String {
    let (m10, m100) = (n % 10, n % 100);
    let w = if m10 == 1 && m100 != 11 {
        one
    } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
        few
    } else {
        many
    };
    format!("{} {w}", group_digits(n))
}

/// «6 441 232»: разряды через пунктуационный пробел U+2008 — он шире обычного
/// (0,26 em против 0,2 в YS Text), числа читаются легче.
pub fn group_digits(n: u64) -> String {
    let d = n.to_string();
    let mut out = String::with_capacity(d.len() + d.len() / 3 * 3);
    for (i, ch) in d.chars().enumerate() {
        if i > 0 && (d.len() - i).is_multiple_of(3) {
            out.push('\u{2008}');
        }
        out.push(ch);
    }
    out
}

pub fn tracks_word(n: u64) -> String {
    plural(n, "трек", "трека", "треков")
}

pub fn listeners_word(n: u64) -> String {
    format!("{} в месяц", plural(n, "слушатель", "слушателя", "слушателей"))
}

fn fetch(
    net: &Net,
    key: &str,
    track: Option<&Track>,
    load: &Load,
    mut show_ready: impl FnMut(&dyn Fn() -> Data),
) -> Res<Data> {
    let api = &net.api;
    let uid = net.uid.as_str();
    let (kind, arg) = key.split_once(':').unwrap_or((key, ""));
    match kind {
        "search" => {
            let (t, text) = arg.split_once(':').unwrap_or(("all", arg));
            load.wait(api.search_data(text, t)).map(Data::Search)
        }
        "artist" => api
            .artist_full(arg, load, |data| show_ready(&|| Data::Artist(data.clone())))
            .map(Data::Artist),
        "search-landing" => api.search_landing(load).map(Data::SearchLanding),
        "search-suggestions" => api.search_suggestions(load).map(Data::SearchSuggestions),
        "album" => api.album(arg, load).map(|(a, tracks)| {
            Data::List(ListData {
                kind: ListKind::Album,
                title: a.title.clone(),
                covers: a.cover.iter().cloned().collect(),
                tracks: tracks.into(),
                familiar_albums: Vec::new(),
                playlist: None,
                album: Some(a),
                artist: None,
            })
        }),
        "playlist" => {
            let (owner, k) = arg.split_once(':').ok_or("плохой ключ плейлиста")?;
            api.playlist(owner, k, load).map(|(p, tracks)| {
                Data::List(ListData {
                    kind: ListKind::Playlist,
                    title: p.title.clone(),
                    covers: p.covers.clone(),
                    tracks: tracks.into(),
                    familiar_albums: Vec::new(),
                    playlist: Some(p),
                    album: None,
                    artist: None,
                })
            })
        }
        "likes" => api.liked_tracks(uid, load).map(|tracks| {
            Data::List(ListData {
                kind: ListKind::Likes,
                title: "Мне нравится".into(),
                covers: net
                    .cached_likes_cover()
                    .or_else(|| api.likes_cover(uid, load))
                    .into_iter()
                    .collect(),
                tracks: tracks.into(),
                familiar_albums: Vec::new(),
                playlist: None,
                album: None,
                artist: None,
            })
        }),
        "artist-tracks" | "familiar" => {
            let info = api.landing_data(&format!("/artists/{arg}/info"), load)?;
            let a = info
                .get("artist")
                .and_then(crate::api::parse_artist)
                .ok_or("нет данных об исполнителе")?;
            let (tracks, familiar_albums) = if kind == "familiar" {
                api.familiar(arg, load)?
            } else {
                (api.artist_tracks(arg, load)?, Vec::new())
            };
            Ok(Data::List(ListData {
                kind: if kind == "familiar" { ListKind::Familiar } else { ListKind::Artist },
                title: a.name.clone(),
                covers: a.cover.iter().cloned().collect(),
                tracks: tracks.into(),
                familiar_albums,
                playlist: None,
                album: None,
                artist: Some(a),
            }))
        }
        "playlists" => api.playlists(uid, load).map(Data::Playlists),
        "lyrics" => api
            .lyrics_with(track.ok_or("нет метаданных трека")?, load)
            .map(Data::Lyrics),
        "collection" => api
            .collection(uid, load, |data| {
                show_ready(&|| Data::Collection(data.clone()))
            })
            .map(Data::Collection),
        "history" => crate::history::load(api, load).map(Data::History),
        "skeleton" => {
            let v = api.landing_data(&format!("/landing/skeleton/{arg}?showWizard=false"), load)?;
            let tabs = v
                .pointer("/blocks")
                .and_then(|b| b.as_array())
                .and_then(|a| a.iter().find_map(|b| b.pointer("/data/source/uri").and_then(|u| u.as_str()).filter(|u| u.ends_with("/tabs"))))
                .and_then(|u| api.landing_data(u, load).ok());
            Ok(Data::Skeleton(crate::landing::parse_skeleton(&v, tabs.as_ref())))
        }
        "lblock" => {
            let (kind, uri) = arg.split_once('|').ok_or("плохой ключ блока")?;
            api.landing_data(uri, load)
                .map(|v| Data::Block(crate::landing::parse_block(kind, &v)))
        }
        _ => Err(format!("неизвестный ключ {key}")),
    }
}

impl Net {
    pub fn new(api: Api, uid: String, notify: Notify) -> Self {
        Net {
            api,
            uid,
            store: Default::default(),
            playlist_jobs: Default::default(),
            notify,
            toast: Default::default(),
        }
    }

    pub fn edit_playlist(&self, key: String, edit: impl FnOnce(&Net) + Send + 'static) {
        {
            let mut jobs = self.playlist_jobs.lock().unwrap();
            if let Some(queue) = jobs.get_mut(&key) {
                queue.push_back(Box::new(edit));
                return;
            }
            jobs.insert(key.clone(), Default::default());
        }
        let net = self.clone();
        background(move || {
            edit(&net);
            loop {
                let next = {
                    let mut jobs = net.playlist_jobs.lock().unwrap();
                    let Some(next) = jobs.get_mut(&key).and_then(|queue| queue.pop_front()) else {
                        jobs.remove(&key);
                        return;
                    };
                    next
                };
                next(&net);
            }
        });
    }

    pub fn update_playlist_field(&self, key: &str, field: &str, value: &str) {
        self.patch_playlist(key, Some((field, value)));
    }

    pub fn forget_playlist(&self, key: &str) {
        self.patch_playlist(key, None);
    }

    fn patch_playlist(&self, key: &str, change: Option<(&str, &str)>) {
        let Some((uid, kind)) = key
            .strip_prefix("playlist:")
            .and_then(|id| id.split_once(':'))
        else {
            return;
        };
        let matches = |p: &Playlist| p.uid == uid && p.kind == kind;
        let update = |p: &mut Playlist| {
            if !matches(p) {
                return true;
            }
            match change {
                Some(("name", title)) => p.title = title.to_owned(),
                Some(("description", text)) => p.description = text.to_owned(),
                None => return false,
                _ => {}
            }
            true
        };
        let mut store = self.store.lock().unwrap();
        let prefix = format!("{key}@");
        store.retain(|cached, slot| {
            let list = cached.starts_with(&prefix);
            if list && change.is_none() {
                if let Some(request) = &slot.request {
                    request.cancel();
                }
                return false;
            }
            if !list && cached != "playlists" && cached != "collection" {
                return true;
            }
            if slot.loading {
                slot.refresh_again = true;
            }
            let Some(Ok(data)) = &mut slot.data else {
                return true;
            };
            let next = match data.as_ref() {
                Data::List(l) if l.playlist.as_ref().is_some_and(matches) => {
                    let mut l = l.clone();
                    if let Some(p) = &mut l.playlist {
                        update(p);
                        l.title.clone_from(&p.title);
                    }
                    Data::List(l)
                }
                Data::Playlists(pls) if pls.iter().any(matches) => {
                    let mut pls = pls.clone();
                    pls.retain_mut(update);
                    Data::Playlists(pls)
                }
                Data::Collection(c)
                    if c.playlist_tabs.iter().any(|(_, ps)| ps.iter().any(matches)) =>
                {
                    let mut c = c.clone();
                    for (_, ps) in &mut c.playlist_tabs {
                        ps.retain_mut(update);
                    }
                    Data::Collection(c)
                }
                _ => return true,
            };
            *data = Arc::new(next);
            true
        });
    }

    #[cfg(test)]
    pub(crate) fn seed(&self, key: &str, data: Option<Result<Data, String>>) {
        self.store.lock().unwrap().insert(
            Self::cache_key(key).into_owned(),
            Slot {
                request: None,
                lyrics_track: None,
                loading: data.is_none(),
                data: data.map(|v| v.map(Arc::new)),
                refresh_again: false,
                idle: false,
                at: Instant::now(),
            },
        );
    }

    pub fn same_session(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.store, &other.store)
    }

    fn cancel_requests(&self, stale: impl Fn(&str) -> bool) {
        self.store.lock().unwrap().retain(|key, slot| {
            let Some(request) = &slot.request else { return true };
            if !stale(key) { return true; }
            request.cancel();
            false
        });
    }

    pub fn retain_searches(&self, main: Option<&str>, quick: Option<&str>, overview: bool) {
        self.cancel_requests(|key| match key {
            "search-landing" | "search-suggestions" => !overview,
            _ => key.starts_with("search:") && Some(key) != main && Some(key) != quick,
        });
    }

    pub fn retain_landing(&self, active: &[String]) {
        self.cancel_requests(|key| {
            (key.starts_with("lblock:") || key.starts_with("skeleton:"))
                && !active.iter().any(|name| name == key)
        });
    }

    pub fn end_session(&self) {
        let mut store = self.store.lock().unwrap();
        for slot in store.values() {
            if let Some(request) = &slot.request {
                request.cancel();
            }
        }
        store.clear();
    }

    pub fn cancel_lyrics(&self) {
        self.cancel_requests(|key| key.starts_with("lyrics:"));
    }

    fn cached_likes_cover(&self) -> Option<String> {
        let store = self.store.lock().unwrap();
        let slot = store.get("collection")?;
        if slot.loading || slot.refresh_again {
            return None;
        }
        let Data::Collection(c) = slot.data.as_ref()?.as_ref().ok()?.as_ref() else {
            return None;
        };
        c.likes_cover.clone()
    }

    pub fn retain_details(&self, visible: Option<&str>, requested: Option<&str>, history: bool) {
        let visible = visible.map(Self::cache_key);
        let requested = requested.map(Self::cache_key);
        self.cancel_requests(|key| {
            if key == "history" {
                return !history;
            }
            let kind = key.split([':', '@']).next().unwrap_or("");
            matches!(
                kind,
                "album" | "playlist" | "artist" | "artist-tracks" | "familiar" | "likes"
            ) && Some(key) != visible.as_deref()
                && Some(key) != requested.as_deref()
        });
    }

    pub fn leave_collection(&self) {
        if let Some(slot) = self.store.lock().unwrap().get_mut("collection") {
            slot.idle = true;
        }
    }

    pub fn invalidate_idle(&self, key: &str) {
        let cache_key = Self::cache_key(key);
        let mut store = self.store.lock().unwrap();
        if let Some(slot) = store.get_mut(cache_key.as_ref()) {
            if slot.loading { slot.refresh_again = true; } else { store.remove(cache_key.as_ref()); }
        }
    }

    pub fn retry_failed(&self, key: &str) {
        let cache_key = Self::cache_key(key);
        let mut store = self.store.lock().unwrap();
        if store.get(cache_key.as_ref()).is_some_and(|s| !s.loading && matches!(s.data, Some(Err(_)))) {
            store.remove(cache_key.as_ref());
        }
    }

    fn cache_key(key: &str) -> std::borrow::Cow<'_, str> {
        if matches!(key.split(':').next(), Some("album" | "lyrics" | "playlist" | "likes" | "familiar")) {
            format!("{key}@{}", crate::anticensor::revision()).into()
        } else {
            key.into()
        }
    }

    /// None — ещё грузится.
    pub fn get(&self, key: &str) -> Option<Result<Arc<Data>, String>> {
        self.get_with_track(key, None)
    }

    pub fn get_with_track(&self, key: &str, track: Option<&Track>) -> Option<Result<Arc<Data>, String>> {
        let mut st = self.store.lock().unwrap();
        let cache_key = Self::cache_key(key);
        if let Some(s) = st.get_mut(cache_key.as_ref()) {
            s.idle = false;
            if s.loading || !matches!(s.data, Some(Err(_))) || s.at.elapsed().as_secs() < 15 {
                if !matches!(s.data, Some(Err(_))) { s.at = Instant::now(); }
                return s.data.clone();
            }
        }
        let request = Arc::new(Load::default());
        st.insert(
            cache_key.to_string(),
            Slot {
                request: Some(request.clone()),
                lyrics_track: track.cloned(),
                data: None,
                loading: true,
                refresh_again: false,
                idle: false,
                at: Instant::now(),
            },
        );
        drop(st);
        self.load(key, cache_key.into_owned(), track.cloned(), request);
        None
    }

    /// Есть ли ключ в кэше (загружен или грузится), без запроса.
    pub fn peek(&self, key: &str) -> Option<()> {
        self.store.lock().unwrap().contains_key(Self::cache_key(key).as_ref()).then_some(())
    }

    pub fn is_loading(&self, key: &str) -> bool {
        self.store.lock().unwrap().get(Self::cache_key(key).as_ref()).is_some_and(|slot| slot.loading)
    }

    pub fn refresh(&self, key: &str) {
        let mut st = self.store.lock().unwrap();
        let cache_key = Self::cache_key(key);
        if st.get(cache_key.as_ref()).is_some_and(|s| s.idle) {
            if let Some(request) = st.remove(cache_key.as_ref()).and_then(|s| s.request) {
                request.cancel();
            }
            return;
        }
        let Some(slot) = st.get_mut(cache_key.as_ref()) else {
            return;
        };
        if slot.loading {
            slot.refresh_again = true;
            return;
        }
        let request = Arc::new(Load::default());
        slot.loading = true;
        slot.request = Some(request.clone());
        let track = slot.lyrics_track.clone();
        drop(st);
        self.load(key, cache_key.into_owned(), track, request);
    }

    fn load(&self, key: &str, cache_key: String, track: Option<Track>, request: Arc<Load>) {
        let net = self.clone();
        let key = key.to_string();
        let key_is_interactive =
            key.starts_with("lyrics:") || key.starts_with("album:") || key.starts_with("playlist:");
        let search = key.starts_with("search:");
        let execute = move || loop {
            let store = &net.store;
            let notify = &net.notify;
            if request.cancelled() {
                return;
            }
            let mut preview = None;
            let show_ready = |build: &dyn Fn() -> Data| {
                let mut st = store.lock().unwrap();
                let Some(slot) = st.get_mut(&cache_key) else {
                    return;
                };
                if slot.refresh_again || request.cancelled() {
                    return;
                }
                if let Some(data) = &slot.data {
                    let Some(last) = &preview else { return };
                    if !data
                        .as_ref()
                        .is_ok_and(|current| Arc::ptr_eq(current, last))
                    {
                        return;
                    }
                }
                let data = Arc::new(build());
                preview = Some(data.clone());
                slot.data = Some(Ok(data));
                drop(st);
                notify();
            };
            let res = fetch(&net, &key, track.as_ref(), &request, show_ready).map(Arc::new);
            if let Err(e) = &res {
                if !request.cancelled() && !key.starts_with("search:") {
                    let kind = key.split(':').next().unwrap_or("");
                    log(format!("{kind}: {e}"));
                }
            }
            let mut st = store.lock().unwrap();
            if request.cancelled() {
                return;
            }
            let Some(slot) = st.get_mut(&cache_key) else {
                return;
            };
            if std::mem::take(&mut slot.refresh_again) {
                continue;
            }
            match (&slot.data, res) {
                (Some(Ok(_)), Err(_)) => {}
                (_, res) => slot.data = Some(res),
            }
            slot.at = Instant::now();
            slot.loading = false;
            slot.request = None;
            if st.len() > 80 || matches!(st[&cache_key].data.as_ref(), Some(Ok(d)) if matches!(d.as_ref(), Data::List(_))) {
                trim_store(&mut st, &cache_key, 20_000);
            }
            drop(st);
            notify();
            break;
        };
        if search||key_is_interactive {interactive(execute);}else{background(execute);}
    }

    pub fn say(&self, msg: impl Into<String>) {
        *self.toast.lock().unwrap() = Some((msg.into(), Instant::now()));
        (self.notify)();
    }

    /// `what` — название для тоста: трек, альбом или плейлист целиком.
    pub fn add_to_playlist(&self, pl: &Playlist, tracks: Arc<[Track]>, what: String) {
        let pl = pl.clone();
        self.edit_playlist(
            format!("playlist:{}:{}", pl.uid, pl.kind),
            move |me| match me.api.add_to_playlist(&me.uid, &pl.kind, &tracks) {
                Ok(()) => {
                    me.say(format!("«{what}» добавлен в «{}»", pl.title));
                    me.refresh(&format!("playlist:{}:{}", pl.uid, pl.kind));
                    me.refresh("playlists");
                    me.refresh("collection");
                }
                Err(e) => me.say(format!("Не удалось добавить в плейлист: {e}")),
            },
        );
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_collection_reuses_unchanged_results_and_drops_invalidated_reads() {
        let server = crate::test_server::Server::new();
        let net = Net::new(server.api(), "42".into(), Arc::new(|| {}));
        net.seed(
            "collection",
            Some(Ok(Data::Collection(Collection::default()))),
        );
        net.leave_collection();
        assert!(matches!(net.get("collection"), Some(Ok(_))));
        net.refresh("collection");
        let inflight = server.request();
        assert!(inflight.path.contains("playlist-with-likes"));
        net.leave_collection();
        net.refresh("collection");
        inflight.expect_closed();
        for _ in 0..15 {
            net.refresh("collection");
        }
        assert!(net.peek("collection").is_none());
        server.assert_idle();
        assert!(net.get("collection").is_none());
        let next = server.request();
        assert!(next.path.contains("playlist-with-likes"));
        net.end_session();
        next.expect_closed();
        server.assert_idle();
    }

    #[test]
    fn slow_collection_art_does_not_hide_results_and_arrives_later() {
        let server = crate::test_server::Server::new();
        let (wake, updates) = std::sync::mpsc::channel();
        let net = Net::new(
            server.api(),
            "42".into(),
            Arc::new(move || {
                let _ = wake.send(());
            }),
        );
        assert!(net.get("collection").is_none());
        let likes = server.request();
        assert!(likes.path.contains("playlist-with-likes"));
        likes.respond(200, r#"{"result":{"summary":{"count":12500}}}"#);
        let mut cover = None;
        for request in (0..4).map(|_| server.request()).collect::<Vec<_>>() {
            if request.path == "/users/42/playlists/3" {
                cover = Some(request);
            } else if request.path.contains("top/artists") {
                request.respond(
                    200,
                    r#"{"result":{"artists":[{"artist":{"id":12,"name":"A"}}]}}"#,
                );
            } else {
                request.respond(503, "{}");
            }
        }
        let wait = || {
            updates
                .recv_timeout(std::time::Duration::from_secs(8))
                .unwrap()
        };
        wait();
        assert!(net.is_loading("collection"));
        let early = net.get("collection").unwrap().unwrap();
        assert!(
            matches!(early.as_ref(), Data::Collection(c) if c.likes_count == 12500 && c.likes_cover.is_none())
        );
        cover.unwrap().respond(
            200,
            r#"{"result":{"tracks":[{"id":"123"}],"cover":{"uri":"small-%%"}}}"#,
        );
        wait();
        assert!(!net.is_loading("collection"));
        let final_data = net.get("collection").unwrap().unwrap();
        let Data::Collection(c) = final_data.as_ref() else {
            panic!()
        };
        assert_eq!(c.likes_cover.as_deref(), Some("small-%%"));
        assert_eq!(c.top_artists.len(), 1);
        assert_eq!(c.top_artists[0].artist.name, "A");
        server.assert_idle();
    }

    #[test]
    fn collection_uses_its_own_cover_and_releases_pending_sections_at_logout() {
        let server = crate::test_server::Server::new();
        let (wake, updates) = std::sync::mpsc::channel();
        let net = Net::new(
            server.api(),
            "42".into(),
            Arc::new(move || {
                let _ = wake.send(());
            }),
        );
        assert!(net.get("collection").is_none());
        let answer = r#"{"result":{"summary":{"count":9,"cover":{"uri":"inline-%%"}}}}"#;
        server.request().respond(200, answer);
        for _ in 0..3 {
            let item = server.request();
            assert!(!item.path.contains("playlists/3"));
            item.respond(200, "{}");
        }
        loop {
            updates
                .recv_timeout(std::time::Duration::from_secs(8))
                .unwrap();
            if !net.is_loading("collection") {
                break;
            }
        }
        let data = net.get("collection").unwrap().unwrap();
        assert!(
            matches!(data.as_ref(), Data::Collection(c) if c.likes_cover.as_deref()==Some("inline-%%"))
        );
        net.refresh("collection");
        server.request().respond(200, answer);
        let reads: Vec<_> = (0..3).map(|_| server.request()).collect();
        net.end_session();
        for read in reads {
            read.expect_closed();
        }
        assert!(net.peek("collection").is_none());
        server.assert_idle();
    }

    #[test]
    fn leaving_a_feed_cancels_only_its_unfinished_reads() {
        let server = crate::test_server::Server::new();
        let (wake, updates) = std::sync::mpsc::channel();
        let net = Net::new(
            server.api(),
            "42".into(),
            Arc::new(move || {
                let _ = wake.send(());
            }),
        );
        let other = "lblock:WAVES|/row/2";
        for key in ["skeleton:main", "lblock:WAVES|/row/1"] {
            assert!(net.get(key).is_none());
            let request = server.request();
            assert_eq!(request.method, "GET");
            net.retain_landing(&[other.into()]);
            request.expect_closed();
            assert!(net.peek(key).is_none());
        }
        assert!(net.get(other).is_none());
        let request = server.request();
        assert_eq!(request.path, "/row/2");
        net.retain_landing(&[other.into()]);
        request.respond(200, r#"{"result":{}}"#);
        updates
            .recv_timeout(std::time::Duration::from_secs(8))
            .unwrap();
        net.retain_landing(&[]);
        assert!(matches!(net.get(other), Some(Ok(_))));
        server.assert_idle();
    }

    #[test]
    fn failed_search_response_does_not_replace_data_or_block_retry() {
        let server = crate::test_server::Server::new();
        let (wake, updates) = std::sync::mpsc::channel();
        let net = Net::new(
            server.api(),
            "42".into(),
            Arc::new(move || {
                let _ = wake.send(());
            }),
        );
        let key = "search:all:a";
        let reply = |body| {
            server.request().respond(200, body);
            updates
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            net.get(key).unwrap()
        };
        assert!(net.get(key).is_none());
        assert!(reply(r#"{"error":{"name":"busy"}}"#).is_err());
        net.retry_failed(key);
        assert!(net.get(key).is_none());
        let first = reply(r#"{"result":{"tracks":{"results":[{"id":21,"title":"A"}]}}}"#).unwrap();
        assert!(matches!(first.as_ref(), Data::Search(results) if results.tracks[0].id=="21"));
        net.refresh(key);
        let failed = reply(r#"{"result":{"error":"busy"}}"#).unwrap();
        assert!(Arc::ptr_eq(&first, &failed));
        net.refresh(key);
        let empty = reply(r#"{"result":{"tracks":{"results":[]}}}"#).unwrap();
        assert!(matches!(empty.as_ref(), Data::Search(results) if results.tracks.is_empty()));
        server.assert_idle();
    }

    #[test]
    fn retry_discards_only_failures_and_sessions_are_isolated() {
        let api = Api::new("");
        let net = Net::new(api.clone(), "1".into(), Arc::new(|| {}));
        assert!(net.same_session(&net.clone()));
        assert!(!net.same_session(&Net::new(api, "1".into(), Arc::new(|| {}))));
        let key = Net::cache_key("album:42").into_owned();
        net.store.lock().unwrap().insert(
            key,
            Slot {
                request: None,
                lyrics_track: None,
                data: Some(Err("offline".into())),
                loading: false,
                refresh_again: false,
                idle: false,
                at: Instant::now(),
            },
        );
        assert!(matches!(net.get("album:42"), Some(Err(_))));
        net.retry_failed("album:42");
        assert!(net.peek("album:42").is_none());
    }

    #[test]
    fn playlist_write_survives_an_older_inflight_read_and_a_failed_refresh() {
        let server = crate::test_server::Server::new();
        let (wake, updates) = std::sync::mpsc::channel();
        let net = Net::new(
            server.api(),
            "42".into(),
            Arc::new(move || {
                let _ = wake.send(());
            }),
        );
        let a = crate::api::parse_playlist(&serde_json::json!({"uid":42, "kind":5, "title":"До"}))
            .unwrap();
        let b =
            crate::api::parse_playlist(&serde_json::json!({"uid":7, "kind":5, "title":"Чужой"}))
                .unwrap();
        net.seed("playlists", Some(Ok(Data::Playlists(vec![a, b]))));
        let current = || {
            let data = net.get("playlists").unwrap().unwrap();
            let Data::Playlists(rows) = data.as_ref() else {
                unreachable!()
            };
            rows.iter().map(|p| p.title.clone()).collect::<Vec<_>>()
        };
        net.refresh("playlists");
        let old = server.request();
        assert_eq!(old.path, "/users/42/playlists/list");
        net.update_playlist_field("playlist:42:5", "name", "После");
        net.refresh("playlists");
        assert_eq!(current(), ["После", "Чужой"]);
        old.respond(200, r#"{"result":[{"uid":42,"kind":5,"title":"До"}]}"#);
        let fresh = server.request();
        assert_eq!(current(), ["После", "Чужой"]);
        fresh.respond(503, "{}");
        updates
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(current(), ["После", "Чужой"]);
        assert!(!net.is_loading("playlists"));
        net.forget_playlist("playlist:42:5");
        assert_eq!(current(), ["Чужой"]);
        server.assert_idle();
    }

    #[test]
    fn edits_to_one_playlist_are_ordered_without_blocking_a_different_playlist() {
        use std::sync::mpsc;
        let net = Net::new(Api::new(""), "1".into(), Arc::new(|| {}));
        let (events, rx) = mpsc::channel();
        let (go, wait) = mpsc::channel();
        let limit = std::time::Duration::from_secs(5);
        let notify = events.clone();
        net.edit_playlist("playlist:1:5".into(), move |_| {
            notify.send(0).unwrap();
            wait.recv_timeout(limit).unwrap();
        });
        assert_eq!(rx.recv_timeout(limit).unwrap(), 0);
        for id in 1..=16 {
            let notify = events.clone();
            net.edit_playlist("playlist:1:5".into(), move |_| notify.send(id).unwrap());
        }
        net.edit_playlist("playlist:1:6".into(), move |_| events.send(44).unwrap());
        assert_eq!(rx.recv_timeout(limit).unwrap(), 44);
        go.send(()).unwrap();
        for id in 1..=16 {
            assert_eq!(rx.recv_timeout(limit).unwrap(), id);
        }
    }

    #[test]
    fn list_cache_keeps_recent_results_and_active_loads() {
        let mut store = HashMap::new();
        for key in ["old", "new", "loading"] {
            let item = Data::List(ListData {
                kind:ListKind::Likes, title:String::new(), covers:vec![], familiar_albums:vec![],
                tracks:vec![crate::api::parse_track(&serde_json::json!({"id":1,"title":"A"})).unwrap()].into(),
                album:None, playlist:None, artist:None,
            });
            store.insert(
                key.to_string(),
                Slot {
                    request: None,
                    lyrics_track: None,
                    data: Some(Ok(Arc::new(item))),
                    loading: key == "loading",
                    refresh_again: false,
                    idle: false,
                    at: Instant::now(),
                },
            );
        }
        trim_store(&mut store, "new", 1);
        assert!(store.contains_key("loading") && store.contains_key("new") && !store.contains_key("old"));
    }

    #[test]
    fn words() {
        assert_eq!(tracks_word(1), "1 трек");
        assert_eq!(tracks_word(3), "3 трека");
        assert_eq!(tracks_word(11), "11 треков");
        assert_eq!(listeners_word(1964082), "1\u{2008}964\u{2008}082 слушателя в месяц");
    }
}
