//! Неофициальный API Яндекс Музыки.

use base64::Engine as _;
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use reqwest::blocking::{Client, RequestBuilder};
use reqwest::Method;
use serde_json::{json, Value};
use sha2::Sha256;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::stream::Load;
use crate::client::{token_allowed, ANDROID_CLIENT, API_BASE as BASE, MP3_SALT, SIGN_KEY};

mod catalog;

pub const WAVE: &str = "user:onyourwave";

pub type Res<T> = Result<T, String>;

pub enum AccountError {
    Unauthorized,
    Forbidden,
    Unavailable(String),
}

/// Качество звука из настроек: 0 превосходное, 1 оптимальное, 2 экономичное.
pub static QUALITY: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Ссылка на картинку Яндекса: `uri` содержит `%%` вместо размера.
pub fn pic(uri: &str, size: u32) -> String {
    let uri = uri.trim_start_matches("https://").trim_start_matches("http://");
    // get-music-misc отдаёт только эти размеры, на остальные — 404.
    let size = if uri.contains("/get-music-misc/") {
        [30, 40, 50, 75, 80, 100, 150, 160, 200, 300, 400, 460, 600, 700, 800, 1000].into_iter().find(|&s| s >= size).unwrap_or(1000)
    } else {
        [50, 100, 200, 300, 400, 600, 1000].into_iter().find(|&s| s >= size).unwrap_or(1000)
    };
    format!("https://{}", uri.replace("%%", &format!("{size}x{size}")))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Named {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq)]
struct PlaylistSlot {
    revision: u64,
    index: usize,
    album: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WaveBatch {
    pub id: String,
    pub session: String,
    pub station: String,
}

impl WaveBatch {
    pub(crate) fn new(id: &str, session: &str, station: &str) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            id: id.into(),
            session: session.into(),
            station: station.into(),
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Track {
    pub local: Option<std::sync::Arc<std::path::PathBuf>>,
    pub(crate) folder_art_only: bool,
    pub queue_index: Option<usize>,
    pub revisiting: bool,
    /// Ревизия и серверная позиция строки, выбранной пользователем.
    playlist_slot: Option<Box<PlaylistSlot>>,
    pub user_requested: bool,
    pub catalog_only: bool,
    pub id: String,
    pub album_id: Option<String>,
    pub title: String,
    /// «Hardtekk», «Remix» — официальное приложение пишет её серым после названия.
    pub version: String,
    pub artists: String,
    pub artist_list: Vec<Named>,
    pub duration_ms: u64,
    pub cover: Option<String>,
    pub wave_cutout: Option<String>,
    pub explicit: bool,
    pub lyrics: bool,
    pub color: Option<[u8; 3]>,
    /// Для тегов скачанного файла: альбом, год, номер трека.
    pub album_title: String,
    pub year: Option<u32>,
    pub position: Option<u32>,
    /// Пакет волны, из которого пришёл трек: с ним уходит фидбек по этому треку.
    pub(crate) wave_batch: Option<std::sync::Arc<WaveBatch>>,
}

impl Track {
    pub(crate) fn on_device(path: std::path::PathBuf, title: String, artists: String) -> Self {
        use sha2::{Digest, Sha256};
        Self {
            id: format!("local-{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes())),
            local: Some(std::sync::Arc::new(path)),
            title,
            artists,
            ..Default::default()
        }
    }

    /// "trackId:albumId" — такой формат ждут лайки и фидбек волны.
    pub fn full_id(&self) -> String {
        match &self.album_id {
            Some(a) => format!("{}:{}", self.id, a),
            None => self.id.clone(),
        }
    }

    pub(crate) fn same_media(&self, other: &Self) -> bool {
        self.id == other.id
            && self.title == other.title
            && self.version == other.version
            && self.artists == other.artists
            && self.album_id == other.album_id
            && self.album_title == other.album_title
            && self.cover == other.cover
            && self.local == other.local
    }

    pub(crate) fn media_title(&self) -> String {
        let version = self.version.trim();
        if version.is_empty() || self.title.trim_end().ends_with(&format!("({version})")) {
            self.title.clone()
        } else {
            format!("{} ({version})", self.title)
        }
    }

    pub fn cover_url(&self, size: u32) -> Option<String> {
        self.cover.as_deref().map(|c| pic(c, size))
    }
}

#[derive(Clone, Debug)]
pub struct Artist {
    pub id: String,
    pub name: String,
    pub cover: Option<String>,
    pub color: Option<[u8; 3]>,
}

#[derive(Clone, Debug)]
pub struct Album {
    pub id: String,
    pub title: String,
    pub artists: String,
    pub year: Option<u64>,
    pub kind: String,
    pub cover: Option<String>,
    pub likes: u64,
    pub label: String,
    pub artist_cover: Option<String>,
    pub artist_list: Vec<Named>,
}

#[derive(Clone, Debug)]
pub struct Playlist {
    pub public: Option<bool>,
    pub uid: String,
    pub kind: String,
    pub title: String,
    pub owner: String,
    pub covers: Vec<String>,
    pub description: String,
    /// "2026-10-11T09:24:09+00:00"
    pub modified: String,
    pub color: Option<[u8; 3]>,
    pub likes: u64,
    /// Логин владельца — им адресуется плейлист в коде для вставки.
    pub login: String,
}

#[derive(Clone, Debug)]
pub struct TopArtist {
    pub artist: Artist,
    pub seconds: u64,
    pub position: u32,
    /// same, up, down, new
    pub progress: String,
}

/// Блоки страницы «Коллекция» — те же источники, что у официального приложения.
#[derive(Clone, Debug, Default)]
pub struct Collection {
    pub likes_count: u64,
    pub likes_cover: Option<String>,
    pub likes_preview: Vec<Track>,
    pub top_artists: Vec<TopArtist>,
    pub playlist_tabs: Vec<(String, Vec<Playlist>)>,
    pub album_tabs: Vec<(String, Vec<Album>)>,
}

/// Вайб на колесе «Моей волны».
#[derive(Clone, Debug)]
pub struct WheelItem {
    pub name: String,
    pub description: String,
    pub cover: Option<String>,
    pub round: bool,
    pub action: WheelAction,
}

#[derive(Clone, Debug)]
pub enum WheelAction {
    Play(Vec<String>),
    Album(String),
    SharedWave,
    Settings,
}

pub struct WaveRoom {
    pub id: String,
    pub name: String,
    pub members: String,
    pub status: String,
    pub seeds: Vec<String>,
}

impl WaveRoom {
    pub fn playable(&self) -> bool {
        self.status == "ENABLED" && !self.seeds.is_empty()
    }

    pub fn invitation(&self) -> String {
        format!("https://music.yandex.ru/multivibe/{}", self.id)
    }
}

pub struct WaveSetting {
    pub title: String,
    pub options: Vec<(String, String)>,
    pub selected: Option<usize>,
    context: bool,
}

#[derive(Default)]
pub struct WaveFilters {
    seeds: Vec<String>,
    pub groups: Vec<WaveSetting>,
}

impl WaveFilters {
    pub fn selected_seeds(&self) -> Vec<String> {
        let context = self.groups.iter().find(|group| group.context);
        let new_context = context.and_then(|group| group.selected.and_then(|index| group.options.get(index)));
        let old_context = context.and_then(|group| group.options.iter().find(|(_, seed)| self.seeds.contains(seed)));
        let context_changed = old_context != new_context;
        let mut seeds = self.seeds.iter().filter(|seed| {
            if context_changed && !seed.starts_with("setting") {
                return false;
            }
            !self.groups.iter().filter(|group| !group.context).any(|group| {
                group.options.iter().any(|(_, option)| option.split_once(':').map(|(key, _)| key)
                    == seed.split_once(':').map(|(key, _)| key))
            })
        }).cloned().collect::<Vec<_>>();
        seeds.extend(self.groups.iter().filter(|group| !group.context).filter_map(|group| {
            group.selected.and_then(|index| group.options.get(index)).map(|(_, option)| option.clone())
        }));
        if !seeds.iter().any(|seed| !seed.starts_with("setting")) {
            seeds.insert(0, new_context.map_or_else(|| WAVE.to_owned(), |(_, seed)| seed.clone()));
        }
        seeds
    }

    pub fn context_title(&self) -> Option<&str> {
        let group = self.groups.iter().find(|group| group.context)?;
        group.options.get(group.selected?).map(|(title, _)| title.as_str())
    }
}

pub fn personal_wave_seeds(seeds: &[String]) -> bool {
    seeds.first().is_some_and(|seed| seed == WAVE) && seeds[1..].iter().all(|seed| seed.starts_with("setting"))
}

#[derive(Clone, Debug)]
pub struct Pin {
    pub title: String,
    pub subtitle: String,
    pub cover: Option<String>,
    pub round: bool,
    /// album:ID, playlist:UID:KIND, artist:ID, station:STATION
    pub target: String,
}

impl Playlist {
    pub fn seed(&self) -> String {
        format!("playlist:{}_{}", self.uid, self.kind)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Search {
    pub tracks: Vec<Track>,
    pub artists: Vec<Artist>,
    pub albums: Vec<Album>,
    pub playlists: Vec<Playlist>,
}

/// Строка синхронного текста: с какой секунды и до какой (до метки следующей строки).
#[derive(Clone, Debug, PartialEq)]
pub struct SyncLine {
    pub from: f32,
    pub to: Option<f32>,
    pub text: String,
}

#[derive(Clone, Debug, Default)]
pub struct Lyrics {
    /// Пустой текст — проигрыш: строка есть, но не видна.
    pub synced: Vec<SyncLine>,
    /// Правообладатель текста («Источник: …»).
    pub source: String,
    pub text: Vec<String>,
    pub writers: String,
}

/// Откуда брать следующий пакет волны.
pub enum WaveSession {
    New,
    Next(String),
    Clone(String),
}

pub struct WaveQuery<'a> {
    pub station: &'a str,
    pub selected_seeds: Option<Vec<String>>,
    pub session: WaveSession,
    pub queue: &'a [String],
    pub feedbacks: &'a [Value],
    pub incognito: bool,
}

fn expired_wave_message(message: &str) -> bool {
    let code = message
        .trim()
        .to_ascii_lowercase()
        .replace([' ', '_', '-', '.'], "");
    let subject = ["radio", "rotor", "wave"]
        .iter()
        .find_map(|prefix| code.strip_prefix(prefix))
        .unwrap_or(&code);
    matches!(
        subject,
        "sessionexpired"
            | "sessionhasexpired"
            | "sessionnotfound"
            | "sessiondoesnotexist"
            | "sessionnotexist"
    )
}

fn expired_wave_error(value: &Value) -> bool {
    [value.get("error"), value.pointer("/result/error")]
        .into_iter()
        .flatten()
        .any(|error| {
            [
                Some(error),
                error.get("name"),
                error.get("message"),
                error.get("code"),
            ]
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(expired_wave_message)
        })
}

fn missing_wave_session(status: u16, detail: &str) -> bool {
    match status {
        404 | 410 => true,
        400 => {
            expired_wave_message(detail)
                || serde_json::from_str(detail).is_ok_and(|value| expired_wave_error(&value))
        }
        _ => false,
    }
}

fn carry_wave_feedback(body: &mut Value, previous_session: Option<&str>, feedbacks: &[Value]) {
    if let Some(session) = previous_session.filter(|_| !feedbacks.is_empty()) {
        body["sessions"] = json!([{ "sessionId": session, "feedbacks": feedbacks }]);
    }
}

#[cfg(test)]
#[test]
fn wave_retries_temporary_failures_and_preserves_feedback_when_a_session_expires() {
    assert!(!missing_wave_session(408, "connection timeout"));
    assert!(!missing_wave_session(503, "busy"));
    assert!(!missing_wave_session(401, "token expired"));
    assert!(!missing_wave_session(400, "invalid feedback"));
    assert!(!missing_wave_session(
        400,
        "access token expired in session"
    ));
    assert!(!missing_wave_session(400, "authorization session expired"));
    assert!(!missing_wave_session(503, "radio session expired"));
    assert!(missing_wave_session(404, "session missing"));
    assert!(missing_wave_session(410, "gone"));
    assert!(missing_wave_session(400, "session expired"));
    assert!(missing_wave_session(
        400,
        r#"{"error":{"name":"RADIO_SESSION_NOT_FOUND"}}"#
    ));
    assert!(expired_wave_error(
        &json!({"result":{"error":{"name":"radioSessionExpired","message":"Сессия истекла"}}})
    ));
    assert!(!expired_wave_error(
        &json!({"error":{"name":"authorizationSessionExpired"}})
    ));
    assert!(opened_wave(&json!({"sequence":[]}), WAVE, None).is_err());
    assert!(opened_wave(&json!({"sequence":[], "radioSessionId":"   "}), WAVE, None).is_err());
    let feedbacks = vec![session_event("skip", Some("42"), Some(3.0), None, "batch", "from")];
    let mut body = json!({"seeds":[WAVE]});
    carry_wave_feedback(&mut body, Some("old-session"), &feedbacks);
    assert_eq!(body.pointer("/sessions/0/sessionId").and_then(Value::as_str), Some("old-session"));
    assert_eq!(body.pointer("/sessions/0/feedbacks"), Some(&json!(feedbacks)));
}

pub struct Batch {
    pub tracks: Vec<Track>,
    pub unavailable_tail: Option<String>,
    pub liked: Vec<String>,
    pub batch_id: String,
    /// Сессия ротора, в которой получены треки (пусто — старый API станций).
    pub session: String,
    pub seeds: Option<Vec<String>>,
}

#[derive(Clone, Debug)]
pub struct Account {
    pub uid: String,
    pub login: String,
    pub has_plus: bool,
}

#[derive(Clone)]
pub struct Api {
    #[cfg(test)]
    server: Option<std::net::SocketAddr>,
    http: Client,
    token: String,
}

fn s(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub(crate) fn str_of(v: &Value, key: &str) -> String {
    s(v.get(key)).unwrap_or_default()
}

pub(crate) fn hex_color(v: Option<&Value>) -> Option<[u8; 3]> {
    let h = v?.as_str()?.trim_start_matches('#');
    if h.len() != 6 {
        return None;
    }
    let n = u32::from_str_radix(h, 16).ok()?;
    Some([(n >> 16) as u8, (n >> 8) as u8, n as u8])
}

fn artists_of(v: &Value) -> Vec<Named> {
    let Some(artists) = v.get("artists").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut names = Vec::with_capacity(artists.len().min(4));
    for artist in artists {
        if let Some(name) = artist.get("name").and_then(Value::as_str) {
            names.push(Named {
                id: str_of(artist, "id"),
                name: name.to_owned(),
            });
        }
    }
    names
}

fn join_names(a: &[Named]) -> String {
    let Some((first, rest)) = a.split_first() else {
        return String::new();
    };
    let bytes = first.name.len() + rest.iter().map(|n| 2 + n.name.len()).sum::<usize>();
    let mut out = String::with_capacity(bytes);
    out.push_str(&first.name);
    for artist in rest {
        out.push_str(", ");
        out.push_str(&artist.name);
    }
    out
}

fn playlist_revision(list: &Value) -> Option<u64> {
    let v = list.get("revision")?;
    v.as_u64().or_else(|| {
        let n = v.as_str()?;
        n.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| n.parse().ok())
            .flatten()
    })
}

fn playlist_entry_track(
    album: Option<String>,
    mut track: Track,
    revision: Option<u64>,
    index: usize,
) -> Track {
    track.playlist_slot = revision.map(|revision| {
        Box::new(PlaylistSlot {
            revision,
            index,
            album,
        })
    });
    track
}

#[derive(serde::Deserialize)]
struct FavoriteId {
    id: Option<Value>,
}

const TRACK_BATCH: usize = 250;

fn fill_tracks(
    ids: &[String],
    positions: &std::collections::HashMap<String, usize>,
    slots: &mut [Option<Track>],
    mut fetch: impl FnMut(&[String]) -> Res<Vec<Track>>,
) -> Res<()> {
    for chunk in ids.chunks(TRACK_BATCH) {
        for track in fetch(chunk)? {
            if let Some(&index) = positions.get(&track.id) {
                slots[index] = Some(track);
            }
        }
    }
    Ok(())
}

fn ordered_likes(ids: &[String], enabled: bool, fetch: impl FnMut(&[String]) -> Res<Vec<Track>>) -> Res<Vec<Track>> {
    let positions = ids.iter().enumerate().rev().map(|(i, id)| (id.clone(), i)).collect();
    let mut slots = vec![None; ids.len()];
    fill_tracks(ids, &positions, &mut slots, fetch)?;
    Ok(slots.into_iter().enumerate().filter_map(|(i, track)| match track {
        None if enabled => crate::anticensor::list_track(&json!({"id":ids[i]}), true),
        other => other,
    }).collect())
}

#[derive(serde::Deserialize)]
struct PlaylistData<T> {
    tracks: Option<T>,
    #[serde(flatten)]
    metadata: Value,
}

#[derive(Default)]
struct PlaylistRows {
    enabled: bool,
    ids: Vec<String>,
    missing: std::collections::HashMap<String, usize>,
    duplicates: Vec<(usize, usize)>,
    entries: Vec<(usize, Option<String>)>,
    slots: Vec<Option<Track>>,
}

impl<'de> serde::Deserialize<'de> for PlaylistRows {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Rows;
        impl<'de> serde::de::Visitor<'de> for Rows {
            type Value = PlaylistRows;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("список треков")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<PlaylistRows, A::Error> {
                let mut rows = PlaylistRows {
                    enabled: crate::anticensor::enabled(),
                    ..PlaylistRows::default()
                };
                let mut index = 0;
                while let Some(item) = seq.next_element::<Value>()? {
                    rows.push(index, &item);
                    index += 1;
                }
                Ok(rows)
            }
        }
        deserializer.deserialize_seq(Rows)
    }
}

impl PlaylistRows {
    fn push(&mut self, index: usize, item: &Value) {
        let enabled = self.enabled;
        let nested = item.get("track").filter(|r| r.is_object());
        if advertised(item) || nested.is_some_and(advertised) {
            return;
        }
        let row = nested.unwrap_or(item);
        let unavailable = item["available"] == false || row["available"] == false;
        if unavailable && !enabled {
            return;
        }
        let own_id = row["id"].is_number() || row["id"].is_string();
        let track = if !unavailable && row["title"].as_str().is_none_or(str::is_empty) {
            let Some(id) = s(row.get("id")).or_else(|| s(item.get("id"))) else {
                return;
            };
            let first = *self.missing.entry(id.clone()).or_insert(self.slots.len());
            if first == self.slots.len() {
                self.ids.push(id);
            } else {
                self.duplicates.push((first, self.slots.len()));
            }
            None
        } else if own_id && (!unavailable || row["available"] == false) {
            crate::anticensor::list_track(row, enabled)
        } else {
            let Some(id) = s(row.get("id")).or_else(|| s(item.get("id"))) else {
                return;
            };
            let mut metadata = row.clone();
            metadata["id"] = json!(id);
            if unavailable { metadata["available"] = json!(false); }
            crate::anticensor::list_track(&metadata, enabled)
        };
        self.entries.push((index, s(item.get("albumId"))));
        self.slots.push(track);
    }

    fn finish(
        self,
        revision: Option<u64>,
        fetch: impl FnMut(&[String]) -> Res<Vec<Track>>,
    ) -> Res<Vec<Track>> {
        let Self {
            enabled,
            ids,
            missing,
            duplicates,
            entries,
            mut slots,
        } = self;
        fill_tracks(&ids, &missing, &mut slots, fetch)?;
        if enabled {
            for (id, index) in missing {
                if slots[index].is_none() {
                    slots[index] = crate::anticensor::list_track(&json!({"id":id}), true);
                }
            }
        }
        for (first, index) in duplicates {
            slots[index] = slots[first].clone();
        }
        Ok(slots
            .into_iter()
            .zip(entries)
            .filter_map(|(track, (index, album))| {
                let mut track = track?;
                if track.album_id.is_none() {
                    track.album_id = album.clone();
                }
                Some(playlist_entry_track(album, track, revision, index))
            })
            .collect())
    }
}

#[derive(serde::Deserialize)]
struct PlaylistKey {
    id: Option<Value>,
    #[serde(rename = "albumId")]
    album: Option<Value>,
    track: Option<FavoriteId>,
}

impl PlaylistData<Vec<Option<PlaylistKey>>> {
    fn remove_index(&self, track: &Track) -> Res<usize> {
        let items = self.tracks.as_ref().ok_or("нет списка треков")?;
        let slot = track
            .playlist_slot
            .as_ref()
            .ok_or("Нет ревизии показанного плейлиста. Обновите список")?;
        if playlist_revision(&self.metadata) != Some(slot.revision) {
            return Err("Плейлист изменился. Выберите трек ещё раз после обновления".into());
        }
        let item = items
            .get(slot.index)
            .and_then(Option::as_ref)
            .ok_or("трек уже отсутствует в плейлисте")?;
        let id = s(item.id.as_ref()).or_else(|| s(item.track.as_ref()?.id.as_ref()));
        if id.as_ref() != Some(&track.id) || s(item.album.as_ref()) != slot.album {
            return Err("Запись плейлиста изменилась. Обновите список".into());
        }
        Ok(slot.index)
    }
}

#[cfg(test)]
fn playlist_tracks(
    list: &Value,
    enabled: bool,
    fetch: impl FnMut(&[String]) -> Res<Vec<Track>>,
) -> Res<Vec<Track>> {
    let mut rows = PlaylistRows {
        enabled,
        ..PlaylistRows::default()
    };
    if let Some(items) = list["tracks"].as_array() {
        for (index, item) in items.iter().enumerate() {
            rows.push(index, item);
        }
    }
    rows.finish(playlist_revision(list), fetch)
}

#[cfg(test)]
fn playlist_remove_index(list: &Value, track: &Track) -> Res<usize> {
    let data: PlaylistData<Vec<Option<PlaylistKey>>> =
        serde_json::from_value(list.clone()).map_err(|e| e.to_string())?;
    data.remove_index(track)
}

#[cfg(test)]
#[test]
fn removal_uses_unfiltered_server_order() {
    let track = parse_track(&json!({"id": 7, "title": "A"})).unwrap();
    let list = json!({"revision":12,"tracks":[{"id":1,"available":false},{"id":7,"albumId":3},{"id":7,"albumId":3}]});
    let selected = playlist_entry_track(
        s(list["tracks"][2].get("albumId")),
        track.clone(),
        Some(12),
        2,
    );
    assert_eq!(playlist_remove_index(&list, &selected), Ok(2));
    let mut changed = list.clone();
    changed["revision"] = json!("12");
    assert_eq!(playlist_remove_index(&changed, &selected), Ok(2));
    for malformed in [
        json!("-12"),
        json!("+12"),
        json!(""),
        json!(12.1),
        Value::Null,
    ] {
        changed["revision"] = malformed;
        assert!(playlist_remove_index(&changed, &selected).is_err());
    }
    changed["revision"] = json!(13);
    assert!(playlist_remove_index(&changed, &selected).is_err());
    assert!(playlist_remove_index(&list, &track).is_err());

}

fn average_color(v: &Value) -> Option<[u8; 3]> {
    hex_color(v.get("derivedColors")?.get("average"))
}

fn cover_uri(v: &Value) -> Option<&Value> {
    v.get("cover")?.get("uri")
}

fn wave_cutout_url(v: &Value) -> Option<String> {
    [
        v.get("cutoutCover"),
        v.get("artists").and_then(|a| a.get(0)?.get("cutoutCover")),
    ]
    .into_iter()
    .filter_map(|cover| cover?.get("uri")?.as_str())
    .find_map(|uri| {
        let uri = uri.trim().strip_prefix("//").unwrap_or(uri.trim());
        let url = if uri.contains("://") {
            uri.to_owned()
        } else {
            format!("https://{uri}")
        };
        let url = reqwest::Url::parse(&url.replace("%%", "orig")).ok()?;
        (url.scheme() == "https"
            && matches!(
                url.host_str(),
                Some("avatars.yandex.net" | "avatars.mds.yandex.net" | "avatars.yandex.ru")
            )
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none())
        .then(|| url.to_string())
    })
}

pub(crate) fn advertised(v: &Value) -> bool {
    ["ad", "isAd", "isAdvertisement"]
        .iter()
        .any(|key| v.get(key).and_then(Value::as_bool) == Some(true))
        || v.get("advDisclaimer")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        || ["type", "trackType", "contentType"]
            .iter()
            .filter_map(|key| v.get(key)?.as_str())
            .any(|kind| {
                [
                    "ad",
                    "advert",
                    "advertisement",
                    "audio-ad",
                    "audio_ad",
                    "audioad",
                    "preroll",
                    "midroll",
                    "postroll",
                ]
                .iter()
                .any(|tag| kind.eq_ignore_ascii_case(tag))
            })
}

pub(crate) fn parse_track(v: &Value) -> Option<Track> {
    if advertised(v) { return None; }
    if v.get("available").and_then(|x| x.as_bool()) == Some(false) {
        return None;
    }
    let id = s(v.get("id"))?;
    let title = v.get("title")?.as_str()?.to_string();
    let version = str_of(v, "version");
    let artist_list = artists_of(v);
    let album = v.get("albums").and_then(|a| a.as_array()).and_then(|a| a.first());
    let li = v.get("lyricsInfo");
    let flag = |k: &str| li.and_then(|l| l.get(k)).and_then(|x| x.as_bool()).unwrap_or(false);
    Some(Track {
        local: None,
        folder_art_only: false,
        playlist_slot: None,
        queue_index: None,
        revisiting: false,
        user_requested: false,
        catalog_only: false,
        id,
        album_id: album.and_then(|a| s(a.get("id"))),
        title,
        version,
        artists: join_names(&artist_list),
        artist_list,
        duration_ms: v.get("durationMs").and_then(|d| d.as_u64()).unwrap_or(0),
        cover: v.get("coverUri").and_then(|c| c.as_str()).map(String::from),
        wave_cutout: wave_cutout_url(v),
        explicit: v.get("contentWarning").and_then(|c| c.as_str()) == Some("explicit")
            || v.get("explicit").and_then(|c| c.as_bool()).unwrap_or(false),
        lyrics: flag("hasAvailableSyncLyrics") || flag("hasAvailableTextLyrics"),
        color: average_color(v),
        album_title: album.map(|a| str_of(a, "title")).unwrap_or_default(),
        year: album
            .and_then(|a| a.get("year"))
            .and_then(|y| y.as_u64())
            .map(|y| y as u32),
        position: album
            .and_then(|a| a.get("trackPosition")?.get("index"))
            .and_then(|y| y.as_u64())
            .map(|y| y as u32),
        wave_batch: None,
    })
}

pub(crate) fn parse_artist(v: &Value) -> Option<Artist> {
    Some(Artist {
        id: s(v.get("id"))?,
        name: v.get("name")?.as_str()?.to_string(),
        cover: cover_uri(v)
            .or_else(|| v.get("ogImage"))
            .and_then(|u| u.as_str())
            .map(String::from),
        color: average_color(v),
    })
}

pub(crate) fn parse_album(v: &Value) -> Option<Album> {
    parse_album_fields(v, &Value::Null)
}

pub(crate) fn parse_album_fields(v: &Value, parent: &Value) -> Option<Album> {
    let artists = if v.get("artists").is_some() { v } else { parent };
    let artist_list = artists_of(artists);
    Some(Album {
        id: s(v.get("id"))?,
        title: v.get("title")?.as_str()?.to_string(),
        artists: join_names(&artist_list),
        artist_list,
        year: v
            .get("year")
            .and_then(|y| y.as_u64())
            .or_else(|| v.get("releaseDate").or_else(|| parent.get("releaseDate"))
                .and_then(Value::as_str).and_then(|d| d.get(..4)).and_then(|y| y.parse().ok())),
        kind: s(v.get("type")).or_else(|| s(v.get("albumType"))).unwrap_or_default(),
        cover: v
            .get("coverUri")
            .or_else(|| cover_uri(v))
            .and_then(|c| c.as_str())
            .map(String::from),
        likes: v
            .get("likesCount")
            .or_else(|| parent.get("likesCount"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        label: v
            .get("labels")
            .and_then(|a| a.get(0)?.get("name"))
            .and_then(|l| l.as_str())
            .unwrap_or("")
            .to_string(),
        artist_cover: artists
            .get("artists")
            .and_then(|a| cover_uri(a.get(0)?))
            .and_then(|u| u.as_str())
            .map(String::from),
    })
}

pub(crate) fn parse_playlist(v: &Value) -> Option<Playlist> {
    parse_playlist_fields(v, &Value::Null)
}

pub(crate) fn parse_playlist_fields(v: &Value, parent: &Value) -> Option<Playlist> {
    let cover = v.get("cover");
    let mut covers: Vec<String> = Vec::new();
    if let Some(c) = cover {
        if let Some(u) = c.get("uri").and_then(|u| u.as_str()) {
            covers.push(u.to_string());
        } else if let Some(items) = c.get("itemsUri").and_then(|i| i.as_array()) {
            covers.extend(items.iter().filter_map(|i| i.as_str()).take(4).map(String::from));
        }
    }
    if covers.is_empty() {
        if let Some(og) = v.get("ogImage").and_then(|o| o.as_str()) {
            covers.push(og.to_string());
        }
    }
    let owner = v.get("owner");
    Some(Playlist {
        public: match v["visibility"].as_str() {
            Some("public") => Some(true),
            Some("private") => Some(false),
            _ => v["isPublic"].as_bool(),
        },
        uid: s(v.get("uid")).or_else(|| s(owner?.get("uid")))?,
        kind: s(v.get("kind"))?,
        title: str_of(v, "title"),
        owner: owner.map(|o| str_of(o, "name")).filter(|n| !n.is_empty()).or_else(|| owner.map(|o| str_of(o, "login"))).unwrap_or_default(),
        covers,
        description: str_of(v, "description"),
        modified: str_of(v, "modified"),
        color: average_color(v),
        likes: v.get("likesCount").or_else(|| parent.get("likesCount")).and_then(Value::as_u64).unwrap_or(0),
        login: owner.map(|o| str_of(o, "login")).unwrap_or_default(),
    })
}

static LANG: std::sync::RwLock<String> = std::sync::RwLock::new(String::new());

/// «Меньше ИИ»: оригинал шлёт его заголовком в запросах сессий ротора.
pub static LESS_AI: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// «Треки 18+»: выключено — новая сессия волны просит без них (`allowExplicit`), а плеер
/// пропускает треки с пометкой E, как оригинал с фильтром очереди.
pub static ALLOW_EXPLICIT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn allow_explicit() -> bool {
    ALLOW_EXPLICIT.load(std::sync::atomic::Ordering::Relaxed)
}

/// Время для фидбека сессий — ISO 8601 в UTC, как `new Date().toISOString()`.
pub fn iso_now() -> String {
    let d = now();
    let secs = d.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Дата из числа дней с 1970-01-01 (алгоритм civil_from_days).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        d.subsec_millis()
    )
}

/// Фидбек сессии ротора: radioStarted / trackStarted / trackFinished / skip.
pub fn session_event(
    kind: &str,
    track: Option<&str>,
    played: Option<f64>,
    length: Option<f64>,
    batch_id: &str,
    from: &str,
) -> Value {
    let mut event = json!({ "type": kind, "timestamp": iso_now() });
    if kind == "radioStarted" {
        event["from"] = json!(from);
    }
    if let Some(t) = track {
        event["trackId"] = json!(t);
    }
    if let Some(p) = played {
        event["totalPlayedSeconds"] = json!(p);
    }
    if let Some(l) = length {
        event["trackLengthSeconds"] = json!(l);
    }
    let mut body = json!({ "event": event, "from": from });
    if !batch_id.is_empty() && kind != "radioStarted" {
        body["batchId"] = json!(batch_id);
    }
    body
}

fn opened_wave(value: &Value, station: &str, seeds: Option<Vec<String>>) -> Res<Batch> {
    let id = str_of(value, "radioSessionId");
    if id.trim().is_empty() {
        return Err("Сервер не вернул сессию волны".into());
    }
    let mut batch = parse_batch(value, id, station)?;
    batch.seeds = batch.seeds.or(seeds);
    Ok(batch)
}

fn parse_batch(v: &Value, session: String, station: &str) -> Res<Batch> {
    parse_batch_with_mode(v, session, station, crate::anticensor::enabled())
}

fn parse_batch_with_mode(v: &Value, session: String, station: &str, enabled: bool) -> Res<Batch> {
    let batch_id = str_of(v, "batchId");
    let origin = WaveBatch::new(&batch_id, &session, station);
    let mut tracks = Vec::new();
    let mut liked = Vec::new();
    let mut unavailable_tail = None;
    for it in v
        .get("sequence")
        .and_then(|s| s.as_array())
        .into_iter()
        .flatten()
    {
        if advertised(it) {
            continue;
        }
        let Some(row) = it.get("track") else {
            continue;
        };
        if let Some(mut t) = crate::anticensor::list_track(row, enabled) {
            unavailable_tail = None;
            t.wave_batch = Some(origin.clone());
            if it.get("liked").and_then(|x| x.as_bool()) == Some(true) {
                liked.push(t.id.clone());
            }
            tracks.push(t);
        } else if row.get("available") == Some(&Value::Bool(false)) && !advertised(row) {
            let number = |value: &Value| {
                s(Some(value)).filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            };
            if let Some(id) = row.get("id").and_then(number) {
                unavailable_tail = Some(match row.pointer("/albums/0/id").and_then(number) {
                    Some(album) => format!("{id}:{album}"),
                    None => id,
                });
            }
        }
    }
    if !v.get("sequence").is_some_and(Value::is_array) {
        return Err("волна вернула ответ без списка треков".into());
    }
    let seeds = wave_seeds(v.get("wave"));
    Ok(Batch {
        tracks,
        unavailable_tail,
        liked,
        batch_id,
        session,
        seeds,
    })
}

#[cfg(test)]
#[test]
fn rebuilding_an_expired_wave_keeps_the_context_and_feedback_once() {
    for restore in [false, true] {
        let server = crate::test_server::Server::new();
        let api = server.api();
        let feedback = session_event("skip", Some("7:8"), Some(3.0), None, "b", "from");
        let previous = feedback.clone();
        let job = std::thread::spawn(move || {
            let session = if restore {
                WaveSession::Clone("prior".into())
            } else {
                WaveSession::Next("prior".into())
            };
            api.wave_session(
                WaveQuery {
                    station: WAVE,
                    selected_seeds: Some(vec![WAVE.into(), "settingLanguage:russian".into()]),
                    queue: &["7:8".into()],
                    feedbacks: &[feedback],
                    incognito: true,
                    session,
                },
                &Load::default(),
            )
        });
        let prior = server.request();
        assert_eq!(
            prior.path,
            if restore {
                "/rotor/session/prior/clone"
            } else {
                "/rotor/session/prior/tracks"
            }
        );
        prior.respond(
            200,
            r#"{"result":{"error":{"name":"radioSessionExpired"}}}"#,
        );
        let fresh = server.request();
        assert_eq!(fresh.path, "/rotor/session/new");
        let data: Value = serde_json::from_str(&fresh.body).unwrap();
        assert_eq!(data["queue"], json!(["7:8"]));
        assert_eq!(data["seeds"], json!([WAVE, "settingLanguage:russian"]));
        assert_eq!(data["incognito"], true);
        assert_eq!(
            data["sessions"],
            json!([{"sessionId":"prior","feedbacks":[previous]}])
        );
        fresh.respond(
            200,
            r#"{"result":{"radioSessionId":"fresh","sequence":[]}}"#,
        );
        let batch = job.join().unwrap().unwrap();
        assert_eq!(batch.session, "fresh");
        assert_eq!(batch.seeds.unwrap(), [WAVE, "settingLanguage:russian"]);
        server.assert_idle();
    }
}

#[cfg(test)]
#[test]
fn wave_drops_audio_ads_at_both_levels_and_keeps_music_with_similar_titles() {
    let v = json!({"sequence":[
        {"type":"ad","track":{"id":1,"title":"Пауза"}},
        {"track":{"type":"audio-ad","id":2,"title":"Вставка"}},
        {"track":{"id":3,"title":"Реклама"}},
        {"type":"track","track":{"id":4,"title":"Песня","available":false}}
    ]});
    let batch = parse_batch(&v, String::new(), WAVE).unwrap();
    assert_eq!(batch.unavailable_tail.as_deref(), Some("4"));
    assert_eq!(
        batch
            .tracks
            .iter()
            .map(|t| t.id.as_str())
            .collect::<Vec<_>>(),
        ["3"]
    );
    assert!(
        parse_batch(&json!({"sequence":[{"type":"ad"}]}), String::new(), WAVE)
            .unwrap()
            .tracks
            .is_empty()
    );
}

#[cfg(test)]
#[test]
fn unavailable_wave_recording_keeps_its_identity_and_batch() {
    let v = json!({"batchId":"batch", "sequence":[
        {"liked":true, "track":{"id":142464338, "available":false, "albums":[{"id":24720439}]}},
        {"type":"ad", "track":{"id":142464338, "available":false}},
        {"track":{"id":42, "available":false}}
    ]});
    let batch = parse_batch_with_mode(&v, "session".into(), WAVE, true).unwrap();
    assert_eq!(batch.tracks.len(), 1);
    let track = &batch.tracks[0];
    assert!(track.catalog_only && track.explicit);
    assert_eq!(track.full_id(), "142464338:24720439");
    assert_eq!(track.title, "лиза, настя");
    let origin = track.wave_batch.as_deref().unwrap();
    assert_eq!(origin.id, "batch");
    assert_eq!(origin.session, "session");
    assert_eq!(origin.station, WAVE);
    assert_eq!(batch.liked, ["142464338"]);
    assert!(crate::anticensor::list_track(&v["sequence"][0]["track"], false).is_none());
}

#[cfg(test)]
#[test]
fn playlist_rows_keep_their_own_album_when_detail_results_are_unordered() {
    let list = json!({"revision":27,"tracks":[
        {"id":"11","albumId":21},
        {"id":"12","available":false,"track":{"id":12,"available":true,"title":"hidden"}},
        {"id":13,"track":{"title":"parent id","available":true}},
        {"id":14,"track":{"id":14,"isAd":true}},
        {"id":15,"albumId":"25","track":{"id":"15","title":""}},
        {"id":16},
        {"id":11,"albumId":"27"},
        {"id":17,"track":{"id":17,"available":false}},
        {"id":"18","albumId":28,"track":{"id":18,"title":"local","albums":[{"id":99}]}}
    ]});
    let rows = playlist_tracks(&list, false, |ids| {
        assert_eq!(ids, ["11", "15", "16"]);
        Ok(vec![
            parse_track(&json!({"id":15,"title":"other"})).unwrap(),
            parse_track(&json!({"id":11,"title":"old"})).unwrap(),
            parse_track(&json!({"id":12,"title":"unexpected"})).unwrap(),
            parse_track(&json!({"id":11,"title":"new"})).unwrap(),
        ])
    }).unwrap();
    assert_eq!(rows.iter().map(Track::full_id).collect::<Vec<_>>(), ["11:21", "13", "15:25", "11:27", "18:99"]);
    assert_eq!(rows.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(), ["new", "parent id", "other", "new", "local"]);
    assert_eq!(rows.iter().map(|t| playlist_remove_index(&list, t).unwrap()).collect::<Vec<_>>(), [0, 2, 4, 6, 8]);
}

#[cfg(test)]
#[test]
fn missing_tracks_are_resolved_in_pages_without_losing_duplicate_playlist_slots() {
    let mut ids: Vec<_> = (0..523).map(|i| i.to_string()).collect();
    ids.extend(["3".to_owned(), "511".to_owned()]);
    let list = json!({"revision":8, "tracks":ids.iter().map(|id| json!({"id":id})).collect::<Vec<_>>()});
    let mut pages = Vec::new();
    let mut fetch = |chunk: &[String]| {
        pages.push(chunk.len());
        Ok(chunk.iter().rev().filter(|id| *id != "4").map(|id| Track {
            id: id.clone(), title: "title".into(), ..Track::default()
        }).collect())
    };
    let rows = playlist_tracks(&list, false, &mut fetch).unwrap();
    let likes = ordered_likes(&ids, false, fetch).unwrap();
    assert_eq!(pages, [250, 250, 23, 250, 250, 25]);
    let expected = ids.iter().filter(|id| *id != "4").collect::<Vec<_>>();
    assert_eq!(rows.iter().map(|t| &t.id).collect::<Vec<_>>(), expected);
    assert_eq!(likes.iter().map(|t| &t.id).collect::<Vec<_>>(), expected[..522]);
    assert_eq!(playlist_remove_index(&list, &rows[523]), Ok(524));
    assert!(playlist_tracks(&list, false, |chunk| {
        if chunk[0] == "250" { Err("interrupted".to_owned()) } else { Ok(Vec::new()) }
    }).is_err());
}

#[cfg(test)]
#[test]
fn trailer_preserves_order_duplicates_and_accepts_raw_and_wrapped_results() {
    let server = crate::test_server::Server::new();
    for (json, expected) in [
        (
            r#"{"trailer":{"tracks":[{"id":11,"title":"A"},{"track":{"id":11,"title":"B"}}]}}"#,
            vec!["A", "B"],
        ),
        (
            r#"{"result":{"trailer":{"track":{"id":12,"title":"C"}}}}"#,
            vec!["C"],
        ),
        (
            r#"{"result":{"trailer":{"tracks":[]},"track":{"id":13,"title":"D"}}}"#,
            vec!["D"],
        ),
        (r#"{"trailer":{"tracks":[]}}"#, vec![]),
    ] {
        let api = server.api();
        let result = std::thread::spawn(move || api.trailer("tracks/11", &Load::default()));
        let request = server.request();
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/tracks/11/trailer");
        request.respond(200, json);
        let tracks = result.join().unwrap();
        if expected.is_empty() {
            assert!(tracks.is_err());
        } else {
            assert_eq!(
                tracks
                    .unwrap()
                    .1
                    .into_iter()
                    .map(|t| t.title)
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }
    server.assert_idle();
}

#[cfg(test)]
mod playlist_write_tests {
    use super::*;
    use crate::test_server::{Request, Server};
    use std::sync::mpsc;

    fn start_insert(server: &Server) -> mpsc::Receiver<Res<()>> {
        let api = server.api();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut a = parse_track(&json!({"id": 13, "title": "A"})).unwrap();
            a.album_id = Some("20".into());
            let b = parse_track(&json!({"id": 14, "title": "B"})).unwrap();
            let _ = tx.send(api.add_to_playlist("42", "5", &[a.clone(), b, a]));
        });
        rx
    }

    fn revision(server: &Server, body: &str) {
        let req = server.request();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path.split('?').next().unwrap(), "/users/42/playlists/5");
        req.respond(200, body);
    }

    fn insert(server: &Server, expected: &str) -> Request {
        let req = server.request();
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/users/42/playlists/5/change-relative");
        let url = reqwest::Url::parse(&format!("http://localhost/?{}", req.body)).unwrap();
        let fields: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(fields["revision"], expected);
        assert_eq!(fields["kind"], "5");
        let diff: Value = serde_json::from_str(&fields["diff"]).unwrap();
        assert_eq!(
            diff,
            json!([{"op":"insert","at":0,"tracks":[
                {"id":"13","albumId":"20"},{"id":"14"},{"id":"13","albumId":"20"}
            ]}])
        );
        req
    }

    #[test]
    fn read_responses_reject_explicit_errors_but_keep_valid_empty_lists() {
        let status = reqwest::StatusCode::OK;
        for body in [
            r#"{"error":{"message":"busy"}}"#,
            r#"{"error":{"name":"denied"},"result":[]}"#,
            r#"{"ok":false,"result":[]}"#,
            r#"{"success":false,"result":[]}"#,
            r#"{"result":{"error":{"name":"busy"}}}"#,
            r#"{"result":{"success":false}}"#,
        ] {
            assert!(Api::parse_result(status, body).is_err());
            assert!(Api::parse_raw((status, body.into())).is_err());
            assert!(Api::typed_result::<Vec<Value>>((status, body.into())).is_err());
        }
        for body in [
            r#"{"result":[]}"#,
            r#"{"result":[],"error":null}"#,
            r#"{"result":[],"error":false,"success":true}"#,
        ] {
            assert_eq!(Api::parse_result(status, body).unwrap(), json!([]));
            assert_eq!(Api::parse_raw((status, body.into())).unwrap(), json!([]));
            assert!(Api::typed_result::<Vec<Value>>((status, body.into()))
                .unwrap()
                .is_empty());
        }
        let item = json!({"name":"A","error":true});
        let raw = json!({"items":[item]});
        assert_eq!(Api::parse_raw((status, raw.to_string())).unwrap(), raw);
        assert!(Api::parse_result(status, &raw.to_string()).is_err());
        let reply = r#"{"result":{"uid":42,"kind":5,"revision":12,"error":"failed"}}"#;
        assert!(Api::playlist_result::<serde::de::IgnoredAny>((status, reply.into())).is_err());
    }

    #[test]
    fn library_changes_distinguish_accepted_and_declined_replies_with_successful_http_status() {
        let server = Server::new();
        for (status, reply, success) in [
            (204, "", true),
            (200, r#"{"result":{"revision":17},"error":null}"#, true),
            (200, r#"{"result":"ok"}"#, true),
            (200, r#"{"error":{"message":"denied"}}"#, false),
            (200, r#"{"result":{"error":"denied"}}"#, false),
            (200, r#"{"result":false}"#, false),
            (200, r#"{"result":{"success":false}}"#, false),
            (200, r#"{"ok":false}"#, false),
            (200, "<html></html>", false),
            (200, r#"{"result":{"version":9}"#, false),
            (503, r#"{"result":true}"#, false),
        ] {
            for op in [
                "clip",
                "preferences",
                "artist",
                "pin",
                "dislike",
                "settings",
            ] {
                let api = server.api();
                let work = std::thread::spawn(move || match op {
                    "clip" => api.clip_like("42", "19", false),
                    "preferences" => api.save_preferences("rock", &["22".into()], &[]),
                    "artist" => api.like_entity("42", "artists", "19", false),
                    "pin" => api.pin("album:19", true),
                    "dislike" => api.dislike("42", "19:5"),
                    "settings" => api.set_account_setting("value", "true", &Load::default()),
                    _ => unreachable!(),
                });
                server.request().respond(status, reply);
                assert_eq!(work.join().unwrap().is_ok(), success, "{op}: {reply}");
                server.assert_idle();
            }
        }
    }

    #[test]
    fn playlist_insert_retries_only_a_confirmed_conflict_once_and_preserves_every_slot() {
        for status in [200, 412, 503] {
            let server = Server::new();
            let response = start_insert(&server);
            revision(&server, r#"{"result":{"revision":8}}"#);
            insert(&server, "8").respond(412, "{}");
            revision(&server, r#"{"result":{"revision":"9"}}"#);
            insert(&server, "9").respond(status, "{}");
            assert_eq!(
                response
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .is_ok(),
                status == 200
            );
            server.assert_idle();
        }
    }

    #[test]
    fn playlist_insert_never_assumes_a_revision_or_repeats_a_write_after_an_uncertain_response() {
        for body in ["{}", r#"{"result":{"revision":7}}"#] {
            let server = Server::new();
            let response = start_insert(&server);
            revision(&server, body);
            if body != "{}" {
                drop(insert(&server, "7"));
            }
            assert!(response
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .is_err());
            server.assert_idle();
        }
    }

    #[test]
    fn playlist_removal_does_not_retry_against_a_different_revision() {
        let server = Server::new();
        let api = server.api();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let t = parse_track(&json!({"id": 13, "title": "A"})).unwrap();
            let t = playlist_entry_track(Some("20".into()), t, Some(8), 1);
            let _ = tx.send(api.remove_from_playlist("42", "5", &t));
        });
        revision(
            &server,
            r#"{"result":{"revision":8,"tracks":[{"id":13,"albumId":20},{"id":13,"albumId":20}]}}"#,
        );
        let req = server.request();
        let url = reqwest::Url::parse(&format!("http://localhost/?{}", req.body)).unwrap();
        let fields: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(fields["revision"], "8");
        let diff: Value = serde_json::from_str(&fields["diff"]).unwrap();
        assert_eq!(
            diff[0],
            json!({"op":"delete","from":1,"to":2,"tracks":[{"id":"13","albumId":"20"}]})
        );
        req.respond(412, "{}");
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap().is_err());
        server.assert_idle();
    }

    #[test]
    fn playlist_reader_keeps_original_slots_when_revision_follows_the_tracks() {
        let server = Server::new();
        let api = server.api();
        let read = std::thread::spawn(move || api.playlist("42", "5", &Load::default()));
        revision(
            &server,
            r#"{"result":{"tracks":[
            {"id":5,"isAd":true},
            {"track":{"id":8,"title":"first","albums":[{"id":97}]},"albumId":19},
            {"id":9,"track":{"id":9,"contentType":"advertisement"}},
            {"id":8,"track":{"id":8,"title":"last"},"albumId":"21"}
        ],"cover":{"itemsUri":["a","b"]},"kind":5,"owner":{"uid":42},"title":"four","revision":"123"}}"#,
        );
        let (playlist, tracks) = read.join().unwrap().unwrap();
        assert_eq!(playlist.covers, ["a", "b"]);
        assert_eq!(playlist.title, "four");
        assert_eq!(playlist.uid, "42");
        assert_eq!(tracks.len(), 2);
        for (track, (full, expected, album)) in
            tracks.iter().zip([("8:97", 1, "19"), ("8:21", 3, "21")])
        {
            assert_eq!(track.full_id(), full);
            let slot = track.playlist_slot.as_ref().unwrap();
            assert_eq!(slot.revision, 123);
            assert_eq!(slot.index, expected);
            assert_eq!(slot.album.as_deref(), Some(album));
        }
        server.assert_idle();
    }

    #[test]
    fn playlist_writes_reject_truncated_or_declined_acknowledgements_without_retry() {
        for body in [
            r#"{"result":{"tracks":[{"id":13}"#,
            r#"{"error":{"name":"denied"}}"#,
            "{} trailing",
            r#"{"result":false}"#,
            r#"{"result":{"success":false}}"#,
            r#"{"result":{"error":{"name":"denied"}}}"#,
            r#"{"success":false,"result":{"revision":65}}"#,
        ] {
            let server = Server::new();
            let response = start_insert(&server);
            revision(
                &server,
                r#"{"result":{"tracks":[{"id":13}],"revision":"64"}}"#,
            );
            insert(&server, "64").respond(200, body);
            assert!(response
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .is_err());
            server.assert_idle();
        }
    }

    #[test]
    fn playlist_does_not_remove_a_replaced_or_missing_row_with_a_reused_revision() {
        for row in [
            json!({"id":"8","albumId":"4"}),
            json!({"track":{"id":"7"},"albumId":8}),
            json!({"id":7}),
            Value::Null,
        ] {
            let server = Server::new();
            let api = server.api();
            let mut selected = Track {
                id: "7".into(),
                ..Track::default()
            };
            selected = playlist_entry_track(Some("4".into()), selected, Some(11), 1);
            let check = std::thread::spawn(move || api.remove_from_playlist("42", "5", &selected));
            let list = json!({"result":{"revision":11,"tracks":[{"id":7,"albumId":4},row]}});
            revision(&server, &list.to_string());
            assert!(check.join().unwrap().is_err());
            server.assert_idle();
        }
    }

    #[test]
    fn visibility_checks_the_owner_kind_and_state_in_raw_and_wrapped_replies() {
        for (body, expected) in [
            (
                r#"{"result":{"kind":"5","uid":42,"visibility":"private","tracks":[{}]}}"#,
                true,
            ),
            (
                r#"{"kind":5,"owner":{"uid":42},"tracks":[{}],"isPublic":false}"#,
                true,
            ),
            (r#"{"kind":5,"uid":42,"visibility":"public"}"#, false),
            (r#"{"kind":5,"uid":42}"#, false),
            (r#"{"kind":6,"uid":42,"visibility":"private"}"#, false),
            (r#"{"kind":5,"uid":43,"visibility":"private"}"#, false),
        ] {
            let server = Server::new();
            let api = server.api();
            let check = std::thread::spawn(move || api.playlist_visibility("42", "5", false));
            let post = server.request();
            assert_eq!(post.method, "POST");
            assert_eq!(post.path, "/users/42/playlists/5/visibility?value=private");
            post.respond(200, "{}");
            revision(&server, body);
            assert_eq!(check.join().unwrap().is_ok(), expected);
            server.assert_idle();
        }
    }

    #[test]
    fn playlist_cover_enforces_the_size_limit_before_loading_the_payload() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("обложка.PNG");
        let name = path.to_str().unwrap();
        let mut file = std::fs::File::create(&path).unwrap();
        assert!(Api::playlist_cover_body(name, "sep").is_err());
        let image = [0, 1, 2, 254, 255];
        file.write_all(&image).unwrap();
        let form = Api::playlist_cover_body(name, "sep").unwrap();
        let payload = form.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let header = std::str::from_utf8(&form[..payload]).unwrap();
        assert!(header.contains("Content-Type: image/png"));
        assert!(header.contains("filename=\"обложка.PNG\""));
        assert!(!header.contains(dir.path().to_str().unwrap()));
        assert_eq!(&form[payload..payload + image.len()], &image);
        assert!(form.ends_with(b"\r\n--sep--\r\n"));
        file.set_len(20_000_001).unwrap();
        assert!(Api::playlist_cover_body(name, "sep").is_err());
    }
}

#[cfg(test)]
#[test]
fn mixed_playlist_keeps_server_slots_and_duplicate_recordings() {
    let list = json!({"revision":3,"tracks":[
        {"id":"7","track":{"id":7,"title":"first"}},
        {"id":"142464338","albumId":24720439,"track":{"id":142464338,"available":false}},
        {"id":"8"},
        {"id":"42","track":{"id":42,"available":false}},
        {"id":"142464338","albumId":24720439}
    ]});
    let rows = playlist_tracks(&list, true, |ids| {
        assert_eq!(ids, ["8", "142464338"]);
        Ok(vec![parse_track(&json!({"id":8,"title":"middle"})).unwrap()])
    }).unwrap();
    assert_eq!(rows.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["7", "142464338", "8", "142464338"]);
    assert_eq!(rows[1].full_id(), "142464338:24720439");
    assert_eq!(playlist_remove_index(&list, &rows[3]), Ok(4));
    let off = playlist_tracks(&list, false, |_| Ok(Vec::new())).unwrap();
    assert_eq!(off.len(), 1);
}

fn wave_seeds(data: Option<&Value>) -> Option<Vec<String>> {
    let seeds = data?.get("seeds")?.as_array()?.iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>();
    (!seeds.is_empty()).then_some(seeds)
}

fn parse_wave_filters(settings: &Value, seeds: Vec<String>) -> Res<WaveFilters> {
    let selected_group = |title, options: Vec<(String, String)>, context| {
        let selected = options.iter().position(|(_, seed)| seeds.contains(seed));
        (!options.is_empty()).then_some(WaveSetting { title, options, selected, context })
    };
    let contexts = settings.get("blocks").and_then(Value::as_array).into_iter().flatten()
        .find(|block| block.get("type").and_then(Value::as_str) == Some("contexts"))
        .and_then(|block| block.get("items")).and_then(Value::as_array);
    let contexts = contexts.into_iter().flatten().filter_map(|context| {
        let title = s(context.get("name"))?;
        let kind = context.pointer("/id/type")?.as_str()?;
        let tag = context.pointer("/id/tag")?.as_str()?;
        Some((title, format!("{kind}:{tag}")))
    }).collect();
    let mut groups: Vec<_> = selected_group(crate::i18n::tr("По занятию"), contexts, true).into_iter().collect();
    groups.extend(["diversity", "moodEnergy", "language"].into_iter().filter_map(|key| {
        let group = settings.get("settingRestrictions")?.get(key)?;
        let title = s(group.get("name"))?;
        let options = group.get("possibleValues")?.as_array()?.iter().filter_map(|option| {
            if option.get("unspecified").and_then(Value::as_bool) == Some(true) {
                return None;
            }
            Some((s(option.get("name"))?, s(option.get("serializedSeed"))?))
        }).collect::<Vec<_>>();
        selected_group(title, options, false)
    }));
    if groups.is_empty() {
        return Err("Нет доступных настроек".into());
    }
    Ok(WaveFilters { seeds, groups })
}

#[cfg(test)]
#[test]
fn activity_replaces_station_and_keeps_selected_wave_filters() {
    let fixture = json!({
        "blocks": [{"type":"contexts","items":[{"id":{"type":"activity","tag":"road-trip"},"name":"В дороге"}]}],
        "settingRestrictions": {"moodEnergy":{"name":"Под настроение","possibleValues":[
            {"name":"Бодрое","serializedSeed":"settingMoodEnergy:active"},
            {"name":"Спокойное","serializedSeed":"settingMoodEnergy:calm"},
            {"name":"Любое","serializedSeed":"settingMoodEnergy:all","unspecified":true}
        ]}}
    });
    let mut settings = parse_wave_filters(&fixture, vec![
        WAVE.into(), "settingMoodEnergy:active".into(), "settingLanguage:russian".into(),
    ]).ok().unwrap();
    assert_eq!(settings.groups[1].selected, Some(0));
    settings.groups[0].selected = Some(0);
    settings.groups[1].selected = Some(1);
    assert_eq!(settings.context_title(), Some("В дороге"));
    assert_eq!(settings.selected_seeds(), ["activity:road-trip", "settingLanguage:russian", "settingMoodEnergy:calm"]);

    let mut activity = parse_wave_filters(&fixture, settings.selected_seeds()).ok().unwrap();
    activity.groups[0].selected = None;
    activity.groups[1].selected = None;
    assert_eq!(activity.selected_seeds(), [WAVE, "settingLanguage:russian"]);
}

fn parse_wheel_item(item: &Value) -> Option<WheelItem> {
    let data = item.get("data")?;
    if advertised(item) || advertised(data) { return None; }
    let description = str_of(item, "description");
    let (name, cover, round, action) = match item.get("type").and_then(Value::as_str) {
        Some("ALBUM" | "NON_MUSIC") => {
            let album = parse_album(data.get("album")?)?;
            (album.title, album.cover, false, WheelAction::Album(album.id))
        }
        Some("PROMO_LINK") => {
            let url = data.pointer("/action/weblink")?.as_str()?;
            let url = if url.starts_with('/') && !url.starts_with("//") {
                format!("https://music.yandex.ru{url}")
            } else {
                url.to_owned()
            };
            let url = crate::client::browser_url(&url)?;
            let address = reqwest::Url::parse(&url).ok()?;
            let action = if address.host_str() == Some("music.yandex.ru")
                && matches!(address.path().trim_end_matches('/'), "/multivibe" | "/collection/multivibes")
            {
                WheelAction::SharedWave
            } else {
                return None;
            };
            (str_of(data, "title"), s(data.pointer("/cover/uri")), false, action)
        }
        Some("SETTING") => (str_of(data, "title"), s(data.pointer("/cover/uri")), false, WheelAction::Settings),
        Some("WAVE") | None => {
            let wave = data.get("wave")?;
            let seeds = wave.get("seeds")?.as_array()?.iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>();
            if seeds.is_empty() {
                return None;
            }
            let artist = data.pointer("/agent/entity/type").and_then(Value::as_str) == Some("artist");
            (str_of(wave, "name"), s(data.pointer("/agent/cover/uri")), artist, WheelAction::Play(seeds))
        }
        _ => return None,
    };
    (!name.is_empty()).then_some(WheelItem { name, description, cover, round, action })
}

fn room_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
}

pub fn wave_room_invitation(text: &str) -> Option<String> {
    let url = reqwest::Url::parse(text.trim()).ok()?;
    if url.scheme() != "https" || url.host_str() != Some("music.yandex.ru")
        || !url.username().is_empty() || url.password().is_some() || url.port().is_some()
    {
        return None;
    }
    let id = url.path().strip_prefix("/multivibe/")?.trim_end_matches('/');
    room_id(id).then(|| id.to_owned())
}

fn parse_wave_room(data: &Value) -> Option<WaveRoom> {
    let id = data.get("id")?.as_str()?.to_owned();
    if !room_id(&id) {
        return None;
    }
    let owner = data.get("owner");
    let owner_uid = owner.and_then(|owner| s(owner.get("uid")));
    let members = data.get("members").and_then(Value::as_array).into_iter().flatten()
        .filter(|member| s(member.get("uid")) != owner_uid || owner_uid.is_none());
    let names = owner.into_iter().chain(members).filter_map(|member| {
        member.get("name").and_then(Value::as_str).filter(|name| !name.trim().is_empty())
    }).collect::<Vec<_>>().join(" · ");
    let seeds = data.pointer("/wave/seeds").and_then(Value::as_array).into_iter().flatten()
        .filter_map(Value::as_str).filter(|seed| !seed.trim().is_empty()).map(str::to_owned).collect();
    Some(WaveRoom {
        id,
        name: str_of(data, "name"),
        members: names,
        status: str_of(data, "status"),
        seeds,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub struct WaveWords {
    pub text: String,
    pub action: Option<(String, String)>,
    pub fact: bool,
}

fn parse_wave_words(cards: &Value, track_id: &str) -> Option<WaveWords> {
    let group = cards.as_array()?.iter().find(|group| s(group.get("id")).as_deref() == Some(track_id))?;
    group.get("cards")?.as_array()?.iter().filter_map(|item| item.get("card")).find_map(editorial_wave_words)
}

fn editorial_wave_words(card: &Value) -> Option<WaveWords> {
    let tags = card.get("tags").and_then(Value::as_array);
    let tagged = |name| tags.is_some_and(|tags| tags.iter().any(|tag| tag.as_str() == Some(name)));
    let link = card.pointer("/action/weblink").or_else(|| card.pointer("/action/link")).and_then(Value::as_str).unwrap_or_default();
    if advertised(card) || ["PROMO", "ADVERTISEMENT", "AD", "PLUS", "TICKETS"].iter().any(|tag| tagged(*tag))
        || ["speakers", "plus", "tickets", "concerts"].iter().any(|part| link.split(['/', '?', '#', '.']).any(|s| s == *part)) {
        return None;
    }
    let text = card.get("text").and_then(Value::as_str).unwrap_or_default().trim().to_owned();
    let action = card.get("action").and_then(|action| {
        let title = action.get("title")?.as_str()?.trim();
        let link = if tagged("DONATION") {
            action.get("link")
        } else {
            action.get("weblink").or_else(|| action.get("link"))
        }?.as_str()?.trim();
        if title.is_empty() || link.is_empty() {
            return None;
        }
        let target = crate::landing::web_target(link);
        if target.strip_prefix("url:").is_some_and(|url| crate::client::browser_url(url).is_none()) {
            return None;
        }
        Some((title.to_owned(), target))
    });
    (!text.is_empty() || action.is_some()).then_some(WaveWords { text, action, fact: tagged("FACT") })
}

#[cfg(test)]
#[test]
fn wheel_keeps_all_reshuffle_seeds_and_card_actions() {
    let wave = parse_wheel_item(&json!({
        "type": "WAVE",
        "data": {"wave": {"name": "Встряхнуть Мою волну", "seeds": [WAVE, "diversity:reshuffle"]}}
    })).unwrap();
    assert!(matches!(wave.action, WheelAction::Play(seeds) if seeds == [WAVE, "diversity:reshuffle"]));

    let settings = parse_wheel_item(&json!({"type": "SETTING", "data": {"title": "Настроить Мою волну"}})).unwrap();
    assert!(matches!(settings.action, WheelAction::Settings));

    let shared = parse_wheel_item(&json!({
        "type": "PROMO_LINK",
        "data": {"title": "Моя волна на двоих", "action": {"weblink": "/multivibe"}}
    })).unwrap();
    assert!(matches!(shared.action, WheelAction::SharedWave));
}

#[cfg(test)]
#[test]
fn shared_wave_changes_accept_empty_success_and_reject_errors_inside_http_success() {
    for reply in ["", "ok", "true", r#"{"result":true}"#, r#"{"error":null,"result":{}}"#] {
        assert!(Api::simple_change_result(reply).is_ok(), "{reply}");
    }
    for reply in ["false", "{", r#"{"result":false}"#, r#"{"result":{"success":false}}"#,
        r#"{"error":{"name":"denied"}}"#, r#"{"result":{"error":"denied"}}"#]
    {
        assert!(Api::simple_change_result(reply).is_err(), "{reply}");
    }
}

#[cfg(test)]
#[test]
fn shared_wave_requires_server_seeds_and_accepts_only_music_invites() {
    let draft = parse_wave_room(&json!({
        "id": "room-uid", "status": "DRAFT",
        "owner": {"uid": 12, "name":"Лена"}, "members": [{"uid":12, "name":"Лена"}]
    })).unwrap();
    assert!(!draft.playable());
    assert_eq!(draft.members, "Лена");
    let ready = parse_wave_room(&json!({
        "id": "room-uid", "name": "В пути", "status": "ENABLED",
        "owner": {"uid": 12, "name":"Лена"}, "members": [{"uid":13, "name":"Никита"}],
        "wave": {"seeds":["server-room:room-uid","server-mode:shared"]}
    })).unwrap();
    assert!(ready.playable());
    assert_eq!(ready.seeds, ["server-room:room-uid", "server-mode:shared"]);
    assert_eq!(wave_room_invitation(&ready.invitation()).as_deref(), Some("room-uid"));
    assert!(wave_room_invitation("https://music.yandex.ru@other.example/multivibe/1").is_none());
    assert!(wave_room_invitation("https://music.yandex.ru/multivibe/%2Fa").is_none());
    assert!(wave_room_invitation("https://music.yandex.ru/multivibe/").is_none());
}

#[cfg(test)]
#[test]
fn wave_words_use_the_first_editorial_card_for_the_requested_track() {
    let cards = json!([
        {"id": "7", "cards": [
            {"card": {"text": "На Станции ваши треки звучат без лишних нажатий", "action": {
                "title": "Выбрать Колонку", "weblink": "/speakers", "link": "https://example.org/unused"
            }}},
            {"card": {"tags": ["FACT"], "text": "Следующая карточка"}}
        ]},
        {"id": 8, "cards": [{"card": {"tags": ["FACT"], "text": "  Факт об артисте  "}}]}
    ]);
    let fact = parse_wave_words(&cards, "8").unwrap();
    assert!(fact.fact);
    assert_eq!(fact.text, "Факт об артисте");
    let next = parse_wave_words(&cards, "7").unwrap();
    assert!(next.fact);
    assert_eq!(next.text, "Следующая карточка");
    assert!(next.action.is_none());
    assert!(parse_wave_words(&cards, "9").is_none());

    let invalid = json!([{"id": "7", "cards": [{"card": {"action": {"title": "Открыть", "link": "file:///test"}}}]}]);
    assert!(parse_wave_words(&invalid, "7").is_none());
}

#[cfg(test)]
#[test]
fn wave_cutout_prefers_release_then_artist_and_skips_regular_avatars() {
    let mut track = json!({
        "cutoutCover": {"uri": "avatars.yandex.net/get-music-content/release/%%"},
        "artists": [{"cutoutCover": {"uri": "//avatars.yandex.net/get-music-content/artist/%%"},
                     "cover": {"uri": "avatars.yandex.net/get-music-content/avatar/%%"}}]
    });
    assert_eq!(wave_cutout_url(&track).as_deref(), Some("https://avatars.yandex.net/get-music-content/release/orig"));
    track["cutoutCover"]["uri"] = json!("https://avatars.yandex.net@other.example/portrait/%%");
    assert_eq!(wave_cutout_url(&track).as_deref(), Some("https://avatars.yandex.net/get-music-content/artist/orig"));
    track["artists"][0]["cutoutCover"] = Value::Null;
    assert_eq!(wave_cutout_url(&track), None);
}

/// Язык ответов сервера (названия блоков, описания).
pub fn set_lang(l: &str) {
    *LANG.write().unwrap() = l.to_string();
}

fn lang() -> String {
    let l = LANG.read().unwrap();
    if l.is_empty() { "ru".into() } else { l.clone() }
}

/// Дата релиза по Москве: «13 октября 2026 г.».
fn release_date(iso: &str) -> String {
    const MONTHS: [&str; 12] = [
        "января", "февраля", "марта", "апреля", "мая", "июня", "июля", "августа", "сентября", "октября", "ноября", "декабря",
    ];
    let n = |r: std::ops::Range<usize>| iso.get(r).and_then(|s| s.parse::<u32>().ok());
    let (Some(mut y), Some(mut m), Some(mut d)) = (n(0..4), n(5..7), n(8..10)) else { return String::new() };
    if !(1..=12).contains(&m) {
        return String::new();
    }
    if n(11..13).unwrap_or(0) + 3 >= 24 {
        let days = match m {
            2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        };
        d += 1;
        if d > days {
            d = 1;
            m += 1;
            if m > 12 {
                m = 1;
                y += 1;
            }
        }
    }
    format!("{d} {} {y} г.", MONTHS[m as usize - 1])
}

/// Карточка альбома в сетке: под названием исполнители и «2026 · Сингл».
pub fn album_card(a: &Album) -> Card {
    let year = a.year.map(|y| y.to_string()).unwrap_or_default();
    let kind = album_kind_word(&a.kind);
    Card {
        title: a.title.clone(),
        subtitle: a.artists.clone(),
        year: match (year.is_empty(), kind) {
            (_, "Альбом") => year,
            (true, k) => k.to_string(),
            (false, k) => format!("{year} · {k}"),
        },
        likes: None,
        covers: a.cover.iter().cloned().collect(),
        round: false,
        explicit: false,
        target: format!("album:{}", a.id),
    }
}

pub fn playlist_card(p: &Playlist) -> Card {
    Card {
        title: p.title.clone(),
        subtitle: String::new(),
        year: String::new(),
        likes: None,
        covers: p.covers.clone(),
        round: false,
        explicit: false,
        target: format!("playlist:{}:{}", p.uid, p.kind),
    }
}

pub fn artist_card(a: &Artist) -> Card {
    Card {
        title: a.name.clone(),
        subtitle: String::new(),
        year: String::new(),
        likes: None,
        covers: a.cover.iter().cloned().collect(),
        round: true,
        explicit: false,
        target: format!("artist:{}", a.id),
    }
}

/// Блок «Новый релиз» исполнителя: `{ release: { album, artists, releaseDate } }`.
fn release_card(v: &Value) -> Option<Card> {
    let rel = v.get("release")?;
    let a = parse_album_fields(rel.get("album")?, rel)?;
    let meta: Vec<String> = [release_date(&str_of(rel, "releaseDate")), album_kind_word(&a.kind).to_string()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    Some(Card {
        title: a.title,
        subtitle: a.artists,
        year: meta.join(" · "),
        likes: None,
        covers: a.cover.into_iter().collect(),
        round: false,
        explicit: false,
        target: format!("album:{}", a.id),
    })
}

pub fn album_kind_word(kind: &str) -> &'static str {
    match kind {
        "single" => "Сингл",
        "compilation" => "Сборник",
        "podcast" => "Подкаст",
        "audiobook" => "Аудиокнига",
        _ => "Альбом",
    }
}

fn parse_pin(v: &Value) -> Option<Pin> {
    let d = v.get("data")?;
    let cover = |p: &str| d.pointer(p).and_then(|u| u.as_str()).map(String::from);
    Some(match v.get("type")?.as_str()? {
        "album_item" => Pin {
            title: str_of(d, "title"),
            subtitle: album_kind_word(&str_of(d, "albumType")).into(),
            cover: cover("/cover/uri"),
            round: false,
            target: format!("album:{}", s(d.get("id"))?),
        },
        "playlist_item" => Pin {
            title: str_of(d, "title"),
            subtitle: "Плейлист".into(),
            cover: cover("/cover/uri"),
            round: false,
            target: format!("playlist:{}:{}", s(d.get("uid"))?, s(d.get("kind"))?),
        },
        "artist_item" => Pin {
            title: str_of(d, "name"),
            subtitle: "Артист".into(),
            cover: cover("/cover/uri"),
            round: true,
            target: format!("artist:{}", s(d.get("id"))?),
        },
        "wave_item" => Pin {
            title: str_of(d, "title"),
            subtitle: str_of(d, "header"),
            cover: cover("/backgroundImageUrl").or_else(|| cover("/agent/cover/uri")),
            round: true,
            target: format!("station:{}", str_of(d, "stationId")),
        },
        other => {
            crate::config::log(format!("закреп неизвестного типа {other}"));
            return None;
        }
    })
}

/// Карточка из блока лендинга: альбом, плейлист, исполнитель, подборка.
#[derive(Clone, Debug)]
pub struct Card {
    pub title: String,
    pub subtitle: String,
    pub year: String,
    pub likes: Option<u64>,
    pub covers: Vec<String>,
    pub round: bool,
    pub explicit: bool,
    /// album:ID, playlist:UID:KIND, artist:ID, tag:ID
    pub target: String,
}

pub fn parse_card(it: &Value) -> Option<Card> {
    let d = it.get("data")?;
    let explicit = |v: &Value| v.get("contentWarning").and_then(|c| c.as_str()) == Some("explicit");
    Some(match it.get("type")?.as_str()? {
        "album_item" => {
            let v = d.get("album")?;
            let a = parse_album_fields(v, d)?;
            Card {
                title: a.title,
                subtitle: a.artists,
                year: a.year.map(|y| y.to_string()).unwrap_or_default(),
                likes: None,
                covers: a.cover.into_iter().collect(),
                round: false,
                explicit: explicit(v),
                target: format!("album:{}", a.id),
            }
        }
        "liked_playlist_item" | "playlist_item" => {
            let p = parse_playlist_fields(d.get("playlist")?, d)?;
            Card {
                title: p.title,
                subtitle: String::new(),
                year: String::new(),
                likes: d.get("likesCount").and_then(|x| x.as_u64()),
                covers: p.covers,
                round: false,
                explicit: false,
                target: format!("playlist:{}:{}", p.uid, p.kind),
            }
        }
        "artist_item" => {
            let a = parse_artist(d.get("artist")?)?;
            Card {
                title: a.name,
                subtitle: String::new(),
                year: String::new(),
                likes: None,
                covers: a.cover.into_iter().collect(),
                round: true,
                explicit: false,
                target: format!("artist:{}", a.id),
            }
        }
        "track_item" => {
            let t = parse_track(d.get("track")?)?;
            Card {
                title: t.title,
                subtitle: t.artists,
                year: String::new(),
                likes: None,
                covers: t.cover.into_iter().collect(),
                round: false,
                explicit: t.explicit,
                target: match &t.album_id {
                    Some(a) => format!("album:{a}"),
                    None => format!("track:{}", t.id),
                },
            }
        }
        "mix_card_item" => Card {
            title: str_of(d, "title"),
            subtitle: String::new(),
            year: String::new(),
            likes: None,
            covers: d
                .get("covers")
                .and_then(|c| c.as_array())
                .map(|a| a.iter().filter_map(|c| c.get("uri")?.as_str().map(String::from)).collect())
                .unwrap_or_default(),
            round: false,
            explicit: false,
            target: format!("tag:{}", d.pointer("/action/weblink").and_then(|w| w.as_str()).unwrap_or("").trim_start_matches("/tag/")),
        },
        _ => return None,
    })
}

fn cards(v: &Value) -> Vec<Card> {
    v.get("items").and_then(|i| i.as_array()).map(|a| a.iter().filter_map(parse_card).collect()).unwrap_or_default()
}

/// Строка чарта: трек, место и движение.
#[derive(Clone, Debug)]
pub struct ChartTrack {
    pub track: Track,
    pub position: u32,
    /// same, up, down, new
    pub progress: String,
}

/// Страница поиска до ввода запроса — блоки скелета `Search`.
#[derive(Clone, Debug, Default)]
pub struct SearchLanding {
    pub mixes: Vec<Card>,
    pub missed: Vec<Card>,
    pub new_playlists: Vec<Card>,
    pub chart: Vec<ChartTrack>,
    pub history: Vec<Card>,
}

/// Страница исполнителя — блоки скелета `artist_web`.
#[derive(Clone, Debug, Default)]
pub struct ArtistFull {
    pub id: String,
    pub name: String,
    pub cover: Option<String>,
    pub color: Option<[u8; 3]>,
    pub listeners: Option<u64>,
    pub popular: Vec<Track>,
    pub familiar_tracks: u64,
    pub familiar_albums: u64,
    pub studio: Vec<Card>,
    pub albums: Vec<Card>,
    pub playlists: Vec<Card>,
    pub compilations: Vec<Card>,
    pub similar: Vec<Card>,
    pub release: Option<Card>,
}

fn parse_familiar(data: &Value) -> Res<(Vec<Track>, Vec<Card>)> {
    let v = data.get("result").unwrap_or(data);
    let mut seen = std::collections::HashSet::new();
    let tracks: Vec<_> = ["/collection/tracks", "/wave/tracks"].iter()
        .filter_map(|path| v.pointer(path)?.as_array()).flatten()
        .filter_map(|row| crate::anticensor::list_track(row.get("track").unwrap_or(row), crate::anticensor::enabled()))
        .filter(|t| seen.insert(t.id.clone())).collect();
    let albums: Vec<_> = v.pointer("/collection/albums").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|row| parse_album(row.get("album").unwrap_or(row))).map(|album| album_card(&album)).collect();
    if tracks.is_empty() && albums.is_empty() { return Err("нет знакомых треков и альбомов".into()); }
    Ok((tracks, albums))
}

#[test]
fn familiar_collects_both_sources_and_album_links() {
    let v = json!({"collection":{"tracks":[{"id":1,"title":"A"}],"albums":[{"id":99,"title":"Record"}]},
        "wave":{"tracks":[{"id":1,"title":"A"},{"track":{"id":2,"title":"B"}}]}});
    let (tracks, albums) = parse_familiar(&v).unwrap();
    assert_eq!(tracks.iter().map(|t| &*t.id).collect::<Vec<_>>(), ["1", "2"]);
    assert_eq!(albums[0].target, "album:99");
    assert!(parse_familiar(&json!({"collection":{"albums":[{"id":1,"title":"Only"}]}})).is_ok());
    assert!(parse_familiar(&Value::Null).is_err());
}

#[test]
fn collection_tabs_read_adjacent_fields_only_when_missing() {
    let v = json!({"tabs":[{"title":"Раздел","items":[
        {"data":{"album":{"title":"Один","id":1},"artists":[{"name":"А","cover":{"uri":"a"}}],
            "likesCount":18,"releaseDate":"2024-01-05","playlist":{"kind":4,"title":"Песни","uid":11}}},
        {"data":{"album":{"title":"Два","id":2,"artists":[],"likesCount":0,"releaseDate":null},
            "artists":[{"name":"Б"}],"likesCount":77,"releaseDate":"2020-05-01",
            "playlist":{"kind":2,"title":"Музыка","uid":18,"likesCount":35}}},
        {"data":{"album":null}},{}
    ]}]});
    let albums = tabs(&v, "album", parse_album_fields);
    let list = &albums[0].1;
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].artists, "А");
    assert_eq!(list[0].artist_cover.as_deref(), Some("a"));
    assert_eq!(list[0].year, Some(2024));
    assert_eq!(list[0].likes, 18);
    assert_eq!((list[1].artists.as_str(), list[1].year, list[1].likes), ("", None, 0));
    let playlists = tabs(&v, "playlist", parse_playlist_fields);
    assert_eq!(playlists[0].1.iter().map(|p| p.likes).collect::<Vec<_>>(), [18, 35]);
}

fn tabs<T>(v: &Value, key: &str, f: fn(&Value, &Value) -> Option<T>) -> Vec<(String, Vec<T>)> {
    v.get("tabs")
        .and_then(|t| t.as_array())
        .map(|tabs| {
            tabs.iter()
                .map(|t| {
                    let items = t
                        .get("items")
                        .and_then(|i| i.as_array())
                        .map(|a| a.iter().filter_map(|item| {
                            let data = item.get("data")?;
                            f(data.get(key)?, data)
                        }).collect())
                        .unwrap_or_default();
                    (str_of(t, "title"), items)
                })
                .filter(|(_, items): &(String, Vec<T>)| !items.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn parse_top_artist(v: &Value) -> Option<TopArtist> {
    Some(TopArtist {
        artist: parse_artist(v.get("artist")?)?,
        seconds: v.get("listenTimeSeconds").and_then(|x| x.as_u64()).unwrap_or(0),
        position: v.pointer("/top/position").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
        progress: v.pointer("/top/progress").and_then(|x| x.as_str()).unwrap_or("same").to_string(),
    })
}

pub(crate) fn parse_lrc(text: &str) -> Vec<SyncLine> {
    fn stamp(line: &str) -> Option<(f32, &str)> {
        let rest = line.trim_start().strip_prefix('[')?;
        let (clock, tail) = rest.split_once(']')?;
        let (minutes, seconds) = clock.split_once(':')?;
        if minutes.is_empty() || !minutes.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let minutes = minutes.parse::<u32>().ok()?;
        let (seconds, fraction) = seconds.split_once(['.', ',', ':']).unwrap_or((seconds, ""));
        if seconds.is_empty() || !seconds.bytes().all(|b| b.is_ascii_digit())
            || !fraction.bytes().all(|b| b.is_ascii_digit()) { return None; }
        let seconds = seconds.parse::<u8>().ok()?;
        if seconds >= 60 { return None; }
        let mut time = minutes as f64 * 60.0 + seconds as f64;
        let mut unit = 0.1;
        for digit in fraction.bytes().take(6) {
            time += (digit - b'0') as f64 * unit;
            unit *= 0.1;
        }
        Some((time as f32, tail))
    }

    let mut tagged = Vec::new();
    let mut expanded = 0usize;
    for mut line in text.trim_start_matches('\u{feff}').lines() {
        let start = tagged.len();
        while let Some((time, rest)) = stamp(line) {
            if tagged.len() == 8192 { return Vec::new(); }
            tagged.push((time, ""));
            line = rest;
        }
        expanded = expanded.saturating_add((tagged.len() - start).saturating_mul(line.len()));
        if expanded > 2 << 20 { return Vec::new(); }
        for t in &mut tagged[start..] { t.1 = line; }
    }
    tagged.sort_by(|a,b| a.0.total_cmp(&b.0));
    let mut out = Vec::with_capacity(tagged.len());
    let mut groups = tagged.chunk_by(|a,b| a.0 == b.0).peekable();
    while let Some(group) = groups.next() {
        if group.iter().all(|t|t.1.is_empty()) { continue; }
        let mut text = String::new();
        let mut seen = std::collections::HashSet::new();
        for &(_, raw) in group {
            let line = raw.trim();
            if line.is_empty() || (group.len() > 1 && !seen.insert(line)) { continue; }
            if !text.is_empty() { text.push('\n'); }
            text.push_str(line);
        }
        out.push(SyncLine {
            from: group[0].0,
            to: groups.peek().map(|next| next[0].0),
            text,
        });
    }
    if out.iter().all(|line|line.text.is_empty()) { out.clear(); }
    out
}

fn now() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
}

fn sign(msg: &str) -> Res<String> {
    let mut mac = Hmac::<Sha256>::new_from_slice(SIGN_KEY.as_bytes()).map_err(|e| e.to_string())?;
    mac.update(msg.as_bytes());
    Ok(base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes()))
}

fn xml_tag<'a>(xml: &'a str, name: &str) -> Res<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml.find(&open).ok_or(format!("нет <{name}> в download-info"))? + open.len();
    let end = xml[start..].find(&close).ok_or(format!("нет </{name}>"))? + start;
    Ok(&xml[start..end])
}

fn short(s: &str) -> String {
    s.chars().take(200).collect()
}

fn check_envelope(error: Option<&Value>, ok: Option<&Value>, success: Option<&Value>) -> Res<()> {
    let declined = |flag: Option<&Value>| flag.and_then(Value::as_bool) == Some(false);
    if let Some(error) = error.filter(|e| !e.is_null() && *e != false) {
        let message = ["message", "name"]
            .iter()
            .find_map(|k| error.get(k)?.as_str().filter(|s| !s.trim().is_empty()))
            .unwrap_or("Сервис отклонил запрос");
        return Err(short(message));
    }
    if declined(success) || declined(ok) {
        return Err("Сервис отклонил запрос".into());
    }
    Ok(())
}

fn check_reply(value: &Value) -> Res<()> {
    check_envelope(value.get("error"), value.get("ok"), value.get("success"))
}

fn response_data(mut value: Value, wrapped: bool) -> Res<Value> {
    check_reply(&value)?;
    if let Some(result) = value.get_mut("result") {
        check_reply(result)?;
        if !result.is_null() || !wrapped {
            return Ok(result.take());
        }
    } else if !wrapped {
        return Ok(value);
    }
    Err("Сервис не вернул данные".into())
}

struct ChangeResult(Option<String>);

impl<'de> serde::Deserialize<'de> for ChangeResult {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Read;
        impl<'de> serde::de::Visitor<'de> for Read {
            type Value = ChangeResult;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("подтверждение изменения")
            }

            fn visit_bool<E: serde::de::Error>(self, ok: bool) -> Result<Self::Value, E> {
                Ok(ChangeResult(
                    (!ok).then(|| "Сервер отклонил изменение".into()),
                ))
            }

            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Self::Value, E> {
                self.visit_bool(
                    ["ok", "success", "true"]
                        .iter()
                        .any(|token| text.eq_ignore_ascii_case(token)),
                )
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                #[derive(serde::Deserialize)]
                struct Reply {
                    error: Option<Value>,
                    success: Option<bool>,
                    ok: Option<bool>,
                    result: Option<ChangeResult>,
                }
                let reply: Reply = serde::Deserialize::deserialize(
                    serde::de::value::MapAccessDeserializer::new(map),
                )?;
                if let Some(error) = reply.error.filter(|v| v != false) {
                    let msg = s(error.get("message"))
                        .or_else(|| s(error.get("name")))
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "Сервер отклонил изменение".into());
                    return Ok(ChangeResult(Some(short(&msg))));
                }
                if reply.success == Some(false) || reply.ok == Some(false) {
                    return self.visit_bool(false);
                }
                Ok(reply.result.unwrap_or(ChangeResult(None)))
            }
        }
        deserializer.deserialize_any(Read)
    }
}

impl Api {
    pub fn new(token: &str) -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(120))
            .connect_timeout(Duration::from_secs(10))
            .user_agent("Yandex-Music-API")
            .gzip(true)
            .build()
            .expect("http client");
        Api {
            #[cfg(test)]
            server: None,
            http, token: token.trim().to_string(),
        }
    }

    #[cfg(test)]
    pub(crate) fn local(server: std::net::SocketAddr) -> Self {
        assert!(server.ip().is_loopback());
        Self { server: Some(server), ..Self::new("") }
    }

    /// Настройки аккаунта: `aiContentReductionEnabled` и прочее.
    async fn get_result(&self, path: &str, limit: usize) -> Res<Value> {
        let (status, text) = Load::get_text(self.req(Method::GET, path), limit).await?;
        Self::parse_result(status, &text)
    }

    pub fn account_settings(&self, load: &Load) -> Res<Value> {
        load.wait(self.get_result("/account/settings", 2 << 20))
    }

    pub fn set_account_setting(&self, key: &str, value: &str, load: &Load) -> Res<()> {
        Self::commit_result(load.post_form(
            self.req(Method::POST, "/account/settings"),
            &[(key, value.to_owned())],
            2 << 20,
        )?)
    }

    /// Запрос к API или по адресу из ответа сервера. Токен добавляется, только если адрес
    /// https и на хосте Яндекса: подменённый ответ не уведёт его на чужой сервер.
    fn req(&self, method: Method, path_or_url: &str) -> RequestBuilder {
        self.req_as(method, path_or_url, ANDROID_CLIENT)
    }

    /// Запрос от имени десктопного клиента, с теми же заголовками, что у оригинала.
    /// Заголовок клиента ровно один: reqwest не заменяет заголовок, а добавляет второй.
    fn desktop_req(&self, method: Method, path: &str) -> RequestBuilder {
        self.req_as(method, path, crate::client::desktop_client())
            .header("X-Yandex-Music-Device", crate::client::device_header())
            .header("X-Yandex-Music-Without-Invocation-Info", "1")
    }

    fn req_as(&self, method: Method, path_or_url: &str, client: &str) -> RequestBuilder {
        let url = if path_or_url.starts_with("https://") || path_or_url.starts_with("http://") {
            path_or_url.to_string()
        } else {
            format!("{BASE}{path_or_url}")
        };
        #[cfg(test)]
        let url = if let Some(server) = self.server {
            assert!(path_or_url.starts_with('/'));
            format!("http://{server}{path_or_url}")
        } else {
            url
        };
        let trusted = reqwest::Url::parse(&url).is_ok_and(|u| token_allowed(&u));
        let mut rb = self
            .http
            .request(method, url)
            .header("X-Yandex-Music-Client", client)
            .header("Accept-Language", lang());
        if trusted && !self.token.is_empty() {
            rb = rb.header("Authorization", format!("OAuth {}", self.token));
        }
        rb
    }

    fn send_text(&self, rb: RequestBuilder) -> Res<(reqwest::StatusCode, String)> {
        let resp = rb.send().map_err(|e| format!("сеть: {}", crate::config::chain(&e)))?;
        let status = resp.status();
        let text = resp.text().map_err(|e| format!("сеть: {}", crate::config::chain(&e)))?;
        Ok((status, text))
    }

    /// Запрос к API, возвращает поле `result`.
    fn send(&self, rb: RequestBuilder) -> Res<Value> {
        let (status, text) = self.send_text(rb)?;
        Self::parse_result(status, &text)
    }

    fn parse_result(status: reqwest::StatusCode, text: &str) -> Res<Value> {
        let v: Value =
            serde_json::from_str(text).map_err(|_| format!("HTTP {status}: {}", short(text)))?;
        if !status.is_success() {
            let msg = v
                .pointer("/error/message")
                .or_else(|| v.pointer("/error/name"))
                .and_then(|m| m.as_str())
                .unwrap_or("");
            if status.as_u16() == 401 || status.as_u16() == 403 {
                return Err(format!("нет доступа (HTTP {status}) — токен не подошёл или истёк. {msg}"));
            }
            return Err(format!("HTTP {status}: {msg}"));
        }
        response_data(v, true)
    }

    pub fn account(&self) -> Result<Account, AccountError> {
        let (status, text) = Load::default()
            .metadata(self.req(Method::GET, "/account/status"))
            .map_err(AccountError::Unavailable)?;
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(AccountError::Unauthorized);
        }
        if status == reqwest::StatusCode::FORBIDDEN {
            return Err(AccountError::Forbidden);
        }
        let v = Self::parse_result(status, &text).map_err(AccountError::Unavailable)?;
        let acc = v
            .get("account")
            .ok_or_else(|| AccountError::Unavailable("в ответе нет account".into()))?;
        let uid = s(acc.get("uid"))
            .filter(|id| !id.trim().is_empty())
            .ok_or(AccountError::Unauthorized)?;
        Ok(Account {
            uid,
            login: str_of(acc, "login"),
            has_plus: v.pointer("/plus/hasPlus").and_then(|x| x.as_bool()).unwrap_or(false),
        })
    }

    /// Имя для показа и ссылка на аватар 100×100.
    pub fn about(&self, load: &Load) -> Res<(String, Option<String>)> {
        let v = load.wait(self.get_result("/account/about", 2 << 20))?;
        let name = s(v.get("publicName"))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| str_of(&v, "login"));
        let avatar = s(v.get("avatarId"))
            .map(|id| format!("https://avatars.yandex.net/get-yapic/{id}/islands-retina-50"));
        Ok((name, avatar))
    }

    /// Блоки лендингов отвечают так же, как официальному приложению для Windows.
    async fn landing_section(&self, path: &str) -> Res<Value> {
        Self::parse_raw(Load::get_text(self.desktop_req(Method::GET, path), 16 << 20).await?)
    }

    pub(crate) fn landing_data(&self, path: &str, load: &Load) -> Res<Value> {
        load.wait(self.landing_section(path))
    }

    pub(crate) async fn history_items(
        &self,
        body: &Value,
    ) -> Result<Value, (Option<reqwest::StatusCode>, String)> {
        let request = self.desktop_req(Method::POST, "/music-history/items");
        let response = Load::post_data(request, body, 16 << 20)
            .await
            .map_err(|e| (None, e))?;
        let status = response.0;
        Self::parse_raw(response).map_err(|e| (Some(status), e))
    }

    pub fn post_raw(&self, path: &str, body: &Value, load: &Load) -> Res<Value> {
        Self::parse_raw(load.post_json(self.desktop_req(Method::POST, path), body)?)
    }

    fn send_raw(&self, rb: RequestBuilder) -> Res<Value> {
        Self::parse_raw(self.send_text(rb)?)
    }

    fn parse_raw((status, text): (reqwest::StatusCode, String)) -> Res<Value> {
        if !status.is_success() {
            return Err(format!("HTTP {status}: {}", short(&text)));
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        response_data(v, false)
    }

    /// Трейлер исполнителя, альбома или плейлиста: заголовок и несколько треков.
    /// `path` — `artists/<id>`, `albums/<id>` или `users/<uid>/playlists/<kind>`.
    pub fn trailer(&self, path: &str, load: &Load) -> Res<(String, Vec<Track>)> {
        let request = self.desktop_req(Method::GET, &format!("/{path}/trailer"));
        let v = Self::parse_raw(load.response_text(request, 12 << 20)?)?;
        let t = v.get("trailer").unwrap_or(&v);
        let title = t
            .get("title")
            .and_then(|x| x.as_str())
            .unwrap_or("Трейлер")
            .to_string();
        let mut tracks: Vec<Track> = t
            .get("tracks")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| parse_track(item.get("track").unwrap_or(item)))
            .collect();
        if tracks.is_empty() {
            tracks.extend(
                t.get("track")
                    .or_else(|| v.get("track"))
                    .and_then(parse_track),
            );
        }
        if tracks.is_empty() {
            return Err("трейлер недоступен".into());
        }
        Ok((title, tracks))
    }

    /// Обложка «Мне нравится» — это плейлист kind 3.
    pub fn likes_cover(&self, uid: &str, load: &Load) -> Option<String> {
        load.wait(self.fetch_likes_cover(uid)).ok()
    }

    async fn fetch_likes_cover(&self, uid: &str) -> Res<String> {
        #[derive(serde::Deserialize)]
        struct Answer {
            result: Summary,
        }
        #[derive(serde::Deserialize)]
        struct Summary {
            cover: Cover,
        }
        #[derive(serde::Deserialize)]
        struct Cover {
            uri: String,
        }

        let request = self.req(Method::GET, &format!("/users/{uid}/playlists/3"));
        let (status, text) = Load::get_text(request, 64 << 20).await?;
        if !status.is_success() {
            return Err(format!("HTTP {status}"));
        }
        let answer: Answer = serde_json::from_str(&text).map_err(|error| error.to_string())?;
        Ok(answer.result.cover.uri)
    }

    pub fn collection(
        &self,
        uid: &str,
        load: &Load,
        show_ready: impl FnOnce(&Collection),
    ) -> Res<Collection> {
        use futures_lite::future::zip;
        let likes = self.landing_data(
            "/landing-blocks/collection/playlist-with-likes?count=8",
            load,
        )?;
        let data = std::cell::RefCell::new(Collection {
            likes_count: likes.pointer("/summary/count").and_then(|c| c.as_u64()).unwrap_or(0),
            likes_cover: ["/summary/cover/uri", "/summary/coverUri", "/cover/uri"]
                .iter()
                .find_map(|path| {
                    likes
                        .pointer(path)?
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                }),
            likes_preview: likes
                .get("tracks")
                .and_then(|t| t.as_array())
                .map(|a| a.iter().filter_map(parse_track).collect())
                .unwrap_or_default(),
            ..Default::default()
        });
        drop(likes);
        let section = |path| async move {
            let request = self.desktop_req(Method::GET, path);
            Self::parse_raw(Load::get_text(request, 4 << 20).await?)
        };
        load.wait(async {
            let cover = async {
                if data.borrow().likes_cover.is_none() {
                    let uri = self.fetch_likes_cover(uid).await.ok();
                    data.borrow_mut().likes_cover = uri;
                }
            };
            let artists = async {
                if let Ok(top) = section("/personal/top/artists/month?count=5").await {
                    data.borrow_mut().top_artists = top
                        .get("artists")
                        .and_then(|a| a.as_array())
                        .map(|a| a.iter().filter_map(parse_top_artist).collect())
                        .unwrap_or_default();
                }
            };
            let playlists = async {
                if let Ok(pls) = section(
                    "/landing-blocks/collection/playlists-liked-and-playlists-created?count=8",
                )
                .await
                {
                    data.borrow_mut().playlist_tabs = tabs(&pls, "playlist", parse_playlist_fields);
                }
            };
            let albums = async {
                if let Ok(albums) =
                    section("/landing-blocks/collection/albums-liked-and-albums-presaved?count=8")
                        .await
                {
                    data.borrow_mut().album_tabs = tabs(&albums, "album", parse_album_fields);
                }
            };
            let mut sections = std::pin::pin!(zip(zip(artists, playlists), zip(albums, cover)));
            if tokio::time::timeout(Duration::from_millis(350), sections.as_mut())
                .await
                .is_err()
            {
                show_ready(&data.borrow());
                sections.await;
            }
            Ok(())
        })?;
        Ok(data.into_inner())
    }

    pub fn mixed_search(&self, text: &str, kind: &str, load: &Load) -> Res<Value> {
        let request = self.desktop_req(Method::GET, "/search/instant/mixed")
            .query(&[("text", text), ("type", kind), ("page","0"), ("page-size","40"), ("with-best-results","true")]);
        Self::parse_raw(load.response_text(request, 12 << 20)?)
    }

    pub fn clip_like(&self, uid: &str, id: &str, add: bool) -> Res<()> {
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) { return Err("Клип недоступен".into()); }
        let path = format!("/users/{uid}/likes/clips");
        let request = if add {
            self.desktop_req(Method::POST,&format!("{path}/add")).query(&[("clip-id",id)])
        } else {
            self.desktop_req(Method::POST,&format!("{path}/{id}/remove"))
        };
        self.simple_change(request)
            .map_err(|_| "Не удалось обновить коллекцию".into())
    }

    pub fn save_preferences(&self, genre: &str, liked: &[String], removed: &[String]) -> Res<()> {
        let request = self.desktop_req(Method::POST, "/feed/wizard2-new/finish")
            .json(&json!({"genre":genre,"likedArtists":liked,"unlikedArtists":removed}));
        self.simple_change(request)
            .map_err(|_| "Не удалось сохранить предпочтения".into())
    }

    pub fn search_suggestions(&self, load: &Load) -> Res<Vec<String>> {
        let data = self.landing_data("/search/suggestions/q2v", load)?;
        Ok(data
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| item.get("query").and_then(Value::as_str).map(str::to_owned))
            .collect())
    }

    pub fn search_landing(&self, load: &Load) -> Res<SearchLanding> {
        use futures_lite::future::zip;
        let mixes = cards(&self.landing_data("/landing/block/mixes/mixes_music", load)?);
        let section =
            |path| async move { cards(&self.landing_section(path).await.unwrap_or_default()) };
        let ((chart, missed), (new_playlists, history)) = load.wait(async {
            Ok(zip(
                zip(
                    self.landing_section("/landing/block/chart"),
                    section("/landing/block/editorial/compilation/foreign"),
                ),
                zip(
                    section("/landing-blocks/new-playlists"),
                    section("/landing-blocks/history"),
                ),
            )
            .await)
        })?;
        let chart = chart.unwrap_or_default();
        Ok(SearchLanding {
            mixes,
            missed,
            new_playlists,
            history,
            chart: chart
                .pointer("/chart/tracks")
                .and_then(|t| t.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| {
                            Some(ChartTrack {
                                track: parse_track(x.get("track")?)?,
                                position: x.pointer("/chart/position").and_then(|p| p.as_u64()).unwrap_or(0) as u32,
                                progress: x.pointer("/chart/progress").and_then(|p| p.as_str()).unwrap_or("same").to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    pub fn familiar(&self, id: &str, load: &Load) -> Res<(Vec<Track>, Vec<Card>)> {
        let v = self.landing_data(&format!("/artists/{id}/familiar-you?waveTracksLimit=100&collectionTracksLimit=100&collectionAlbumsLimit=20"),load)?;
        parse_familiar(&v)
    }

    pub fn artist_full(
        &self,
        id: &str,
        load: &Load,
        mut show_ready: impl FnMut(&ArtistFull),
    ) -> Res<ArtistFull> {
        use futures_lite::future::zip;
        let info = self.landing_data(&format!("/artists/{id}/info"), load)?;
        let a = info
            .get("artist")
            .and_then(parse_artist)
            .ok_or("нет данных об исполнителе")?;
        let mut artist = ArtistFull {
            id: a.id,
            name: a.name,
            cover: a.cover,
            color: a.color,
            listeners: info
                .pointer("/stats/lastMonthListeners")
                .and_then(|x| x.as_u64()),
            ..Default::default()
        };
        drop(info);
        show_ready(&artist);
        let get = |path: &'static str| async move {
            self.landing_section(&format!("/artists/{id}/{path}"))
                .await
                .unwrap_or_default()
        };
        let block = |name: &'static str| async move { cards(&get(name).await) };
        let primary = async {
            let tracks = get("tracks").await;
            artist.popular = tracks
                .get("tracks")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(parse_track)
                .take(5)
                .collect();
            drop(tracks);
            if !artist.popular.is_empty() {
                show_ready(&artist);
            }
            get("familiar-you/info?withWaveInfo=true&withCollectionInfo=true").await
        };
        let albums = async {
            let studio = block("blocks/artist-studio-albums").await;
            (studio, block("blocks/artist-albums").await)
        };
        let lists = async {
            let playlists = block("blocks/artist-playlists").await;
            (playlists, block("blocks/artist-compilations").await)
        };
        let more = async {
            let similar = block("blocks/similar-artists").await;
            (similar, release_card(&get("blocks/artist-release").await))
        };
        let ((fam, (studio, albums)), ((playlists, compilations), (similar, release))) =
            load.wait(async { Ok(zip(zip(primary, albums), zip(lists, more)).await) })?;
        Ok(ArtistFull {
            familiar_tracks: fam
                .pointer("/collection/trackCount")
                .and_then(|x| x.as_u64())
                .unwrap_or(0)
                .saturating_add(
                    fam.pointer("/wave/trackCount")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0),
                ),
            familiar_albums: fam
                .pointer("/collection/albumCount")
                .and_then(|x| x.as_u64())
                .unwrap_or(0),
            studio,
            albums,
            playlists,
            compilations,
            similar,
            release,
            ..artist
        })
    }

    /// Закрепить в боковой панели или открепить: album:ID, artist:ID, playlist:UID:KIND, station:ID.
    pub fn pin(&self, target: &str, pin: bool) -> Res<()> {
        let method = if pin { Method::PUT } else { Method::DELETE };
        let (path, query, body): (&str, Vec<(&str, String)>, Value) = if let Some(st) = target.strip_prefix("station:") {
            ("/pin/wave", vec![("seeds", st.to_string())], json!({ "seeds": [st] }))
        } else {
            match target.split(':').collect::<Vec<_>>().as_slice() {
                ["album", id] => ("/pin/album", vec![("id", id.to_string())], json!({ "id": id })),
                ["artist", id] => ("/pin/artist", vec![("id", id.to_string())], json!({ "id": id })),
                ["playlist", uid, kind] => {
                    ("/pin/playlist", vec![("uid", uid.to_string()), ("kind", kind.to_string())], json!({ "uid": uid, "kind": kind }))
                }
                _ => return Err(format!("нельзя закрепить {target}")),
            }
        };
        self.simple_change(self.desktop_req(method, path).query(&query).json(&body))
    }

    /// Лайк альбома или исполнителя: `kind` — albums или artists.
    pub fn like_entity(&self, uid: &str, kind: &str, id: &str, remove: bool) -> Res<()> {
        let action = if remove { "remove" } else { "add-multiple" };
        let field = match kind {
            "albums" => "album-ids",
            "playlists" => "playlist-ids",
            _ => "artist-ids",
        };
        self.send_change(
            self.req(Method::POST, &format!("/users/{uid}/likes/{kind}/{action}"))
                .form(&[(field, id)]),
        )
    }

    /// Вкладки «Смотреть всё» коллекции: block — playlists-liked-and-playlists-created или albums-liked-and-albums-presaved.
    pub fn collection_tabs(&self, block: &str, load: &Load) -> Res<Vec<(String, Vec<Card>)>> {
        let v = self.landing_data(&format!("/landing-blocks/collection/{block}?count=500"), load)?;
        Ok(if block.starts_with("albums") {
            tabs(&v, "album", parse_album_fields).into_iter().map(|(t, a)| (t, a.iter().map(album_card).collect())).collect()
        } else {
            tabs(&v, "playlist", parse_playlist_fields).into_iter().map(|(t, p)| (t, p.iter().map(playlist_card).collect())).collect()
        })
    }

    /// Все альбомы исполнителя: path — direct-albums или also-albums, sort — year или rating.
    pub fn artist_albums(&self, id: &str, path: &str, sort: &str, load: &Load) -> Res<Vec<Card>> {
        let v = self.landing_data(&format!("/artists/{id}/{path}?page=0&page-size=200&sort-by={sort}"), load)?;
        Ok(v.get("albums").and_then(|a| a.as_array()).map(|a| a.iter().filter_map(parse_album).map(|a| album_card(&a)).collect()).unwrap_or_default())
    }

    pub fn similar_artists(&self, id: &str, load: &Load) -> Res<Vec<Card>> {
        let v = self.landing_data(&format!("/artists/{id}/similar"), load)?;
        Ok(v.get("similarArtists")
            .and_then(|a| a.as_array())
            .map(|a| a.iter().filter_map(parse_artist).map(|a| artist_card(&a)).collect())
            .unwrap_or_default())
    }

    /// Понравившиеся исполнители, как на странице «Исполнители» коллекции.
    pub fn liked_artists(&self, uid: &str, load: &Load) -> Res<Vec<Artist>> {
        load.wait(self.artist_pages(uid, parse_artist))
    }

    async fn artist_pages<T>(&self, uid: &str, parse: fn(&Value) -> Option<T>) -> Res<Vec<T>> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for page in 0..100 {
            let path = format!("/users/{uid}/likes/artists/page?page={page}&pageSize=100");
            let request = self.desktop_req(Method::GET, &path);
            let v = Self::parse_raw(Load::get_text(request, 16 << 20).await?)?;
            let Some(rows) = v.get("artists").and_then(Value::as_array) else {
                break;
            };
            let before = seen.len();
            for row in rows {
                if let Some(id) = s(row.get("id")) {
                    if seen.insert(id) {
                        out.extend(parse(row));
                    }
                }
            }
            if rows.len() < 100
                || seen.len() == before
                || v.pointer("/pager/total")
                    .and_then(Value::as_u64)
                    .is_some_and(|total| total > 0 && seen.len() as u64 >= total)
            {
                break;
            }
        }
        Ok(out)
    }

    pub fn entity_likes(
        &self,
        uid: &str,
        load: &Load,
        apply: impl Fn(&'static str, Res<Vec<String>>),
    ) -> Res<()> {
        use futures_lite::future::zip;
        let artists = async {
            apply(
                "artists",
                self.artist_pages(uid, |row| s(row.get("id"))).await,
            );
        };
        let albums = async {
            apply("albums", self.liked_album_ids(uid).await);
        };
        let playlists = async {
            apply("playlists", self.liked_playlist_keys(uid).await);
        };
        load.wait(async {
            zip(artists, zip(albums, playlists)).await;
            Ok(())
        })
    }

    fn typed_result<T: serde::de::DeserializeOwned>(
        (status, text): (reqwest::StatusCode, String),
    ) -> Res<T> {
        #[derive(serde::Deserialize)]
        struct Answer<T> {
            result: Option<T>,
            error: Option<Value>,
            ok: Option<Value>,
            success: Option<Value>,
        }
        if !status.is_success() {
            Self::parse_result(status, &text)?;
        }
        let reply = serde_json::from_str::<Answer<T>>(&text).map_err(|error| error.to_string())?;
        check_envelope(
            reply.error.as_ref(),
            reply.ok.as_ref(),
            reply.success.as_ref(),
        )?;
        reply.result.ok_or_else(|| "Сервис не вернул данные".into())
    }

    fn playlist_result<T: serde::de::DeserializeOwned>(
        response: (reqwest::StatusCode, String),
    ) -> Res<PlaylistData<T>> {
        let data: PlaylistData<T> = Self::typed_result(response)?;
        check_reply(&data.metadata)?;
        Ok(data)
    }

    fn send_change(&self, request: RequestBuilder) -> Res<()> {
        Self::commit_result(self.send_text(request)?)
    }

    fn commit_result((status, text): (reqwest::StatusCode, String)) -> Res<()> {
        if !status.is_success() {
            return Self::parse_result(status, &text).map(drop);
        }
        if status == reqwest::StatusCode::NO_CONTENT && text.trim().is_empty() {
            return Ok(());
        }
        Self::check_change(&text)
    }

    fn check_change(text: &str) -> Res<()> {
        let reply = serde_json::from_str::<ChangeResult>(text)
            .map_err(|_| "Сервер не подтвердил изменение".to_owned())?;
        reply.0.map_or(Ok(()), Err)
    }

    async fn favorites<T: serde::de::DeserializeOwned>(&self, uid: &str, kind: &str) -> Res<T> {
        let request = self.req(Method::GET, &format!("/users/{uid}/likes/{kind}"));
        Self::typed_result(Load::get_text(request, 64 << 20).await?)
    }

    /// Понравившиеся плейлисты как цели: playlist:UID:KIND.
    async fn liked_playlist_keys(&self, uid: &str) -> Res<Vec<String>> {
        #[derive(serde::Deserialize)]
        struct Row {
            playlist: Option<List>,
        }
        #[derive(serde::Deserialize)]
        struct List {
            uid: Option<Value>,
            kind: Option<Value>,
            owner: Option<Owner>,
        }
        #[derive(serde::Deserialize)]
        struct Owner {
            uid: Option<Value>,
        }
        let rows: Vec<Option<Row>> = self.favorites(uid, "playlists").await?;
        Ok(rows
            .into_iter()
            .flatten()
            .filter_map(|row| {
                let item = row.playlist?;
                let uid = s(item.uid.as_ref()).or_else(|| s(item.owner.as_ref()?.uid.as_ref()))?;
                Some(format!("playlist:{uid}:{}", s(item.kind.as_ref())?))
            })
            .collect())
    }

    async fn liked_album_ids(&self, uid: &str) -> Res<Vec<String>> {
        #[derive(serde::Deserialize)]
        struct Row {
            id: Option<Value>,
            album: Option<FavoriteId>,
        }
        let rows: Vec<Option<Row>> = self.favorites(uid, "albums").await?;
        Ok(rows
            .into_iter()
            .flatten()
            .filter_map(|item| s(item.id.as_ref()).or_else(|| s(item.album.as_ref()?.id.as_ref())))
            .collect())
    }

    pub fn wheel(&self, load: &Load) -> Res<Vec<WheelItem>> {
        let v = Self::parse_raw(
            load.post_json(self.desktop_req(Method::POST, "/wheel/new"), &json!({}))?,
        )?;
        Ok(v.get("items")
            .and_then(Value::as_array)
            .ok_or("Сервис не вернул карточки волны")?
            .iter()
            .filter_map(parse_wheel_item)
            .collect())
    }

    pub fn wave_cutout(&self, track: &Track, load: &Load) -> Res<Option<String>> {
        let valid_id = |id: &str| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit());
        if !valid_id(&track.id) || !track.album_id.as_deref().is_none_or(valid_id) {
            return Ok(None);
        }
        let req = self.desktop_req(Method::GET, &format!("/tracks/{}", track.full_id()));
        let result = Self::parse_raw(load.metadata(req)?)?;
        Ok(result.as_array().into_iter().flatten()
            .find(|item| s(item.get("id")).as_deref() == Some(track.id.as_str()))
            .and_then(wave_cutout_url))
    }

    pub fn wave_words(&self, track_id: &str, seeds: &[String], load: &Load) -> Res<Option<WaveWords>> {
        let request = self.desktop_req(Method::POST, "/words/cards");
        let body = json!({
            "trackIds": [track_id],
            "viewedCards": [],
            "viewedBigCards": [],
            "actionProvider": "lumen",
            "waveContext": { "seeds": seeds },
        });
        let cards = Self::parse_raw(load.post_json(request, &body)?)?;
        Ok(parse_wave_words(&cards, track_id))
    }

    pub fn wave_filters(&self, current: Option<&[String]>, load: &Load) -> Res<WaveFilters> {
        let seeds = current
            .map(<[String]>::to_vec)
            .or_else(|| self.wave_settings(load))
            .unwrap_or_else(|| vec![WAVE.to_owned()]);
        let mut request = self.desktop_req(Method::GET, "/rotor/wave/settings");
        for seed in &seeds {
            request = request.query(&[("seeds", seed)]);
        }
        parse_wave_filters(&Self::parse_raw(load.metadata(request)?)?, seeds)
    }

    pub fn pins(&self, load: &Load) -> Res<Vec<Pin>> {
        let v = load.wait(self.get_result("/pins", 8 << 20))?;
        Ok(v.get("pins")
            .and_then(|p| p.as_array())
            .map(|a| a.iter().filter_map(parse_pin).collect())
            .unwrap_or_default())
    }

    fn track_response(&self, ids: &[String], load: &Load) -> Res<(reqwest::StatusCode, String)> {
        let request = self.req(Method::POST, "/tracks");
        load.post_form(request, &[("track-ids", ids.join(","))], 16 << 20)
    }

    fn track_page(&self, ids: &[String], enabled: bool, load: &Load) -> Res<Vec<Track>> {
        catalog::track_list(self.track_response(ids, load)?, enabled)
    }

    // ---------- волна ----------

    fn session_req(&self, path: &str, body: &Value, load: &Load) -> Res<Option<Value>> {
        let mut rb = self.desktop_req(Method::POST, path);
        if LESS_AI.load(std::sync::atomic::Ordering::Relaxed) {
            rb = rb.header("X-Yandex-Music-AI-Content-Rate", "reduced");
        }
        let (status, text) = load.post_json(rb, body)?;
        if !status.is_success() {
            if missing_wave_session(status.as_u16(), &text) {
                return Ok(None);
            }
            return Err(format!("HTTP {status}: {}", short(&text)));
        }
        let value: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        if expired_wave_error(&value) {
            return Ok(None);
        }
        response_data(value, false).map(Some)
    }

    /// Треки волны через сессию ротора, как у оригинала.
    ///
    /// `Session::Next` — следующий пакет: в `queue` уходят трек, на котором сменился трек, и
    /// тот, что заиграл после него, а с ними отложенные фидбеки (пропуск, дослушал), чтобы
    /// сервер подбирал треки уже с их учётом. `Session::Clone` — продолжение волны после
    /// перезапуска: сервер заводит новую сессию с историей старой. Если сессия истекла или
    /// её нет, начинается новая.
    pub fn wave_session(&self, query: WaveQuery<'_>, load: &Load) -> Res<Batch> {
        let WaveQuery { station, selected_seeds, session, queue, feedbacks, incognito } = query;
        let mut previous_session = None;
        match session {
            WaveSession::Next(id) => {
                let mut body = json!({ "queue": queue });
                if !feedbacks.is_empty() {
                    body["feedbacks"] = json!(feedbacks);
                }
                if let Some(v) =
                    self.session_req(&format!("/rotor/session/{id}/tracks"), &body, load)?
                {
                    return parse_batch(&v, id, station);
                }
                previous_session = Some(id);
            }
            WaveSession::Clone(id) => {
                let mut body = json!({
                    "queue": queue,
                    "includeTracksInResponse": true,
                    "includeWaveModel": true,
                    "interactive": false,
                });
                if !allow_explicit() {
                    body["allowExplicit"] = json!(false);
                }
                if incognito {
                    body["incognito"] = json!(true);
                }
                if let Some(v) =
                    self.session_req(&format!("/rotor/session/{id}/clone"), &body, load)?
                {
                    return opened_wave(&v, station, selected_seeds);
                }
                previous_session = Some(id);
            }
            WaveSession::New => {}
        }
        let seeds = selected_seeds.unwrap_or_else(|| {
            vec![station.to_owned()]
        });
        let mut body = json!({
            "seeds": seeds,
            "includeTracksInResponse": true,
            "includeWaveModel": true,
            "interactive": true,
        });
        if !allow_explicit() {
            body["allowExplicit"] = json!(false);
        }
        if incognito {
            body["incognito"] = json!(true);
        }
        if !queue.is_empty() {
            body["queue"] = json!(queue);
        }
        carry_wave_feedback(&mut body, previous_session.as_deref(), feedbacks);
        let v = self
            .session_req("/rotor/session/new", &body, load)?
            .ok_or("Сервер не открыл сессию волны")?;
        opened_wave(&v, station, Some(seeds))
    }

    pub fn wave_rooms(&self, load: &Load) -> Res<Vec<WaveRoom>> {
        let rooms = Self::parse_raw(load.metadata(self.desktop_req(Method::GET, "/wave/rooms"))?)?;
        let rooms = rooms.as_array().ok_or("Некорректный список совместных волн")?;
        rooms.iter().map(parse_wave_room).collect::<Option<Vec<_>>>()
            .ok_or_else(|| "Некорректный список совместных волн".into())
    }

    pub fn create_wave_room(&self) -> Res<WaveRoom> {
        let room = self.send_raw(self.desktop_req(Method::POST, "/wave/rooms"))?;
        parse_wave_room(&room).ok_or_else(|| "Некорректный ответ при создании волны".into())
    }

    pub fn join_wave_room(&self, id: &str) -> Res<WaveRoom> {
        let enter = |id: &str| self.desktop_req(Method::PUT, &format!("/wave/rooms/{id}/enter"));
        let (status, text) = self.send_text(enter(id))?;
        let response: Value = serde_json::from_str(&text).map_err(|_| format!("HTTP {status}"))?;
        if status.is_success() {
            return parse_wave_room(&response_data(response, false)?)
                .ok_or_else(|| "Некорректный ответ при входе в волну".into());
        }
        let error = response.get("error").filter(|error| error.is_object()).unwrap_or(&response);
        if ["name", "errorName"].into_iter().any(|key| error.get(key).and_then(Value::as_str) == Some("ROOM_DUPLICATION")) {
            if let Some(existing) = error.pointer("/details/correctRoomId").and_then(Value::as_str).filter(|id| room_id(id)) {
                let room = self.send_raw(enter(existing))?;
                return parse_wave_room(&room).ok_or_else(|| "Некорректный ответ при входе в волну".into());
            }
        }
        Err(format!("HTTP {status}"))
    }

    pub fn rename_wave_room(&self, id: &str, name: &str) -> Res<()> {
        self.simple_change(
            self.desktop_req(Method::PUT, &format!("/wave/rooms/{id}"))
                .json(&json!({ "name": name })),
        )
    }

    pub fn leave_wave_room(&self, id: &str) -> Res<()> {
        self.simple_change(self.desktop_req(Method::PUT, &format!("/wave/rooms/{id}/exit")))
    }

    fn simple_change(&self, request: RequestBuilder) -> Res<()> {
        let (status, text) = self.send_text(request)?;
        if !status.is_success() { return Err(format!("HTTP {status}")); }
        Self::simple_change_result(&text)
    }

    fn simple_change_result(text: &str) -> Res<()> {
        if text.trim().is_empty() || text.trim().eq_ignore_ascii_case("ok") {
            return Ok(());
        }
        Self::check_change(text)
    }

    /// История прослушиваний: оригинал шлёт её при каждой смене трека. Без неё сервер не знает,
    /// что звучало, и рекомендации (волна в том числе) не подстраиваются под вкус.
    pub fn plays(&self, uid: &str, play: &Value, load: &Load) -> Res<()> {
        let now = iso_now();
        let rb = self
            .desktop_req(Method::POST, "/plays")
            .header("X-Yandex-Music-Multi-Auth-User-Id", uid)
            .query(&[("clientNow", now.as_str())]);
        let (status, text) = load.post_json(rb, &json!({ "plays": [play] }))?;
        if status.is_success() {
            Self::simple_change_result(&text)
        } else {
            Err(format!("HTTP {status}: {}", short(&text)))
        }
    }

    /// Настройки «Моей волны» («По характеру», «Под настроение», «По языку»), выбранные в любом
    /// клиенте: seeds `setting…` последней волны, если это была «Моя волна».
    pub fn wave_settings(&self, load: &Load) -> Option<Vec<String>> {
        let request = self.desktop_req(Method::GET, "/rotor/wave/last");
        let v = match load.metadata(request).and_then(Self::parse_raw) {
            Ok(v) => v,
            Err(_) if load.cancelled() => return None,
            Err(e) => {
                crate::config::log(format!("rotor/wave/last: {e}"));
                return None;
            }
        };
        let seeds = wave_seeds(Some(&v))?;
        personal_wave_seeds(&seeds).then_some(seeds)
    }

    /// Отправить фидбек сессии (тело из [`session_event`]).
    pub fn session_feedback(&self, session: &str, body: &Value) -> Res<()> {
        self.session_req(
            &format!("/rotor/session/{session}/feedback/"),
            body,
            &Load::default(),
        )?
        .map(|_| ())
        .ok_or_else(|| "Сессия волны завершена".to_owned())
    }

    /// Фидбек станции: radioStarted / trackStarted / trackFinished / skip.
    pub fn feedback(&self, station: &str, kind: &str, track: Option<&str>, played: Option<f64>, batch_id: &str, from: &str) -> Res<()> {
        let mut body = json!({ "type": kind, "timestamp": now().as_secs_f64() });
        if kind == "radioStarted" {
            body["from"] = json!(from);
        }
        if let Some(t) = track {
            body["trackId"] = json!(t);
        }
        if let Some(p) = played {
            body["totalPlayedSeconds"] = json!(p);
        }
        let mut rb = self.req(Method::POST, &format!("/rotor/station/{station}/feedback")).json(&body);
        if !batch_id.is_empty() {
            rb = rb.query(&[("batch-id", batch_id)]);
        }
        self.send(rb).map(|_| ())
    }

    // ---------- лайки ----------

    pub fn liked_ids(&self, uid: &str, load: &Load) -> Res<Vec<String>> {
        #[derive(serde::Deserialize)]
        struct Likes {
            library: Library,
        }
        #[derive(serde::Deserialize)]
        struct Library {
            tracks: Vec<Option<FavoriteId>>,
        }
        let data: Likes = load.wait(self.favorites(uid, "tracks"))?;
        Ok(data
            .library
            .tracks
            .into_iter()
            .flatten()
            .filter_map(|item| s(item.id.as_ref()))
            .collect())
    }

    pub fn liked_tracks(&self, uid: &str, load: &Load) -> Res<Vec<Track>> {
        let ids = self.liked_ids(uid, load)?;
        let enabled = crate::anticensor::enabled();
        ordered_likes(&ids, enabled, |chunk| self.track_page(chunk, enabled, load))
    }

    pub fn like(&self, uid: &str, track_full_id: &str, remove: bool) -> Res<()> {
        let action = if remove { "remove" } else { "add-multiple" };
        self.send_change(
            self.req(Method::POST, &format!("/users/{uid}/likes/tracks/{action}"))
                .form(&[("track-ids", track_full_id)]),
        )
    }

    pub fn dislike(&self, uid: &str, track_full_id: &str) -> Res<()> {
        self.send_change(
            self.req(Method::POST, &format!("/users/{uid}/dislikes/tracks/add-multiple"))
                .form(&[("track-ids", track_full_id)]),
        )
    }

    // ---------- каталог ----------

    #[cfg(test)]
    pub fn search(&self, text: &str, kind: &str) -> Res<Search> {
        Load::default().wait(self.search_data(text, kind))
    }

    pub(crate) async fn search_data(&self, text: &str, kind: &str) -> Res<Search> {
        let request = self.req(Method::GET, "/search").query(&[("text", text), ("type", kind), ("page", "0"), ("nocorrect", "false")]);
        catalog::search(Load::get_text(request, 12 << 20).await?)
    }

    pub fn artist_tracks(&self, id: &str, load: &Load) -> Res<Vec<Track>> {
        catalog::artist_tracks(|page, size| {
            let path = format!("/artists/{id}/tracks?page={page}&page-size={size}");
            load.wait(Load::get_text(self.req(Method::GET, &path), 16 << 20))
        })
    }

    pub fn album(&self, id: &str, load: &Load) -> Res<(Album, Vec<Track>)> {
        let v = load.wait(self.get_result(&format!("/albums/{id}/with-tracks"), 32 << 20))?;
        let album = parse_album(&v).ok_or("нет данных об альбоме")?;
        let tracks =
            crate::anticensor::restore_album_with_mode(&v, crate::anticensor::enabled(), |ids| {
                let mut rows = Vec::new();
                for chunk in ids.chunks(250) {
                    if load.cancelled() {
                        break;
                    }
                    if let Ok(batch) = self
                        .track_response(chunk, load)
                        .and_then(Self::typed_result::<Vec<Value>>)
                    {
                        rows.extend(batch);
                    }
                }
                rows
            });
        Ok((album, tracks))
    }

    pub fn playlist(&self, uid: &str, kind: &str, load: &Load) -> Res<(Playlist, Vec<Track>)> {
        let request = self.req(Method::GET, &format!("/users/{uid}/playlists/{kind}"));
        let data: PlaylistData<PlaylistRows> =
            Self::playlist_result(load.wait(Load::get_text(request, 128 << 20))?)?;
        let pl = parse_playlist(&data.metadata).ok_or("нет данных о плейлисте")?;
        let rows = data.tracks.unwrap_or_default();
        let enabled = rows.enabled;
        let tracks = rows.finish(playlist_revision(&data.metadata), |chunk| {
            self.track_page(chunk, enabled, load)
        })?;
        Ok((pl, tracks))
    }

    pub fn playlists(&self, uid: &str, load: &Load) -> Res<Vec<Playlist>> {
        let request = self.req(Method::GET, &format!("/users/{uid}/playlists/list"));
        catalog::playlists(load.wait(Load::get_text(request, 32 << 20))?)
    }

    pub fn playlist_visibility(&self, uid: &str, kind: &str, public: bool) -> Res<()> {
        let target = if public { "public" } else { "private" };
        let path = format!("/users/{uid}/playlists/{kind}");
        let (status, _) = self.send_text(self.desktop_req(Method::POST, &format!("{path}/visibility")).query(&[("value", target)]))?;
        if !status.is_success() { return Err(format!("HTTP {status}")); }
        #[derive(serde::Deserialize)]
        struct Response {
            result: Option<PlaylistData<serde::de::IgnoredAny>>,
            #[serde(rename = "tracks")]
            _tracks: Option<serde::de::IgnoredAny>,
            #[serde(flatten)]
            metadata: Value,
        }
        let (status, text) = self.send_text(self.desktop_req(Method::GET, &path))?;
        if !status.is_success() {
            return Err(format!("HTTP {status}: {}", short(&text)));
        }
        let response = serde_json::from_str::<Response>(&text).map_err(|e| e.to_string())?;
        check_reply(&response.metadata)?;
        let data = response
            .result
            .map(|item| item.metadata)
            .unwrap_or(response.metadata);
        check_reply(&data)?;
        if !parse_playlist(&data)
            .is_some_and(|p| p.public == Some(public) && p.uid == uid && p.kind == kind)
        {
            return Err("Сервер не подтвердил доступ к плейлисту".into());
        }
        Ok(())
    }

    pub fn create_playlist(&self, uid: &str, title: &str) -> Res<Playlist> {
        let v = self.send(
            self.req(Method::POST, &format!("/users/{uid}/playlists/create"))
                .form(&[("title", title), ("visibility", "private")]),
        )?;
        parse_playlist(&v).ok_or_else(|| "Яндекс не вернул новый плейлист".into())
    }

    /// Добавляет треки в начало плейлиста одним запросом, порядок сохраняется.
    /// Ревизию берём свежую, иначе API отвечает 412.
    pub fn add_to_playlist(&self, uid: &str, kind: &str, tracks: &[Track]) -> Res<()> {
        if tracks.is_empty() {
            return Ok(());
        }
        #[derive(serde::Serialize)]
        struct Entry<'a> {
            id: &'a str,
            #[serde(rename = "albumId", skip_serializing_if = "Option::is_none")]
            album: Option<&'a str>,
        }
        #[derive(serde::Serialize)]
        struct Insert<'a> {
            op: &'static str,
            at: usize,
            tracks: Vec<Entry<'a>>,
        }
        let diff = serde_json::to_string(&[Insert {
            op: "insert",
            at: 0,
            tracks: tracks
                .iter()
                .map(|t| Entry {
                    id: &t.id,
                    album: t.album_id.as_deref(),
                })
                .collect(),
        }])
        .map_err(|e| e.to_string())?;
        let path = format!("/users/{uid}/playlists/{kind}");
        let insert = || {
            let saved: PlaylistData<serde::de::IgnoredAny> =
                Self::playlist_result(self.send_text(self.req(Method::GET, &path))?)?;
            let revision = playlist_revision(&saved.metadata)
                .ok_or("нет ревизии плейлиста")?
                .to_string();
            self.send_text(
                self.req(Method::POST, &format!("{path}/change-relative"))
                    .form(&[
                        ("kind", kind),
                        ("revision", revision.as_str()),
                        ("diff", diff.as_str()),
                    ]),
            )
        };
        let response = insert()?;
        if response.0.as_u16() == 412 {
            drop(response);
            Self::commit_result(insert()?)
        } else {
            Self::commit_result(response)
        }
    }

    /// Индекс и ревизия должны относиться к одному снимку плейлиста.
    pub fn remove_from_playlist(&self, uid: &str, kind: &str, t: &Track) -> Res<()> {
        let request = self.req(Method::GET, &format!("/users/{uid}/playlists/{kind}"));
        let data: PlaylistData<Vec<Option<PlaylistKey>>> =
            Self::playlist_result(self.send_text(request)?)?;
        let revision = playlist_revision(&data.metadata)
            .ok_or("нет ревизии плейлиста")?
            .to_string();
        let at = data.remove_index(t)?;
        drop(data);
        let mut item = json!({ "id": t.id });
        if let Some(a) = t.playlist_slot.as_ref().and_then(|slot| slot.album.as_ref()).or(t.album_id.as_ref()) {
            item["albumId"] = json!(a);
        }
        let diff =
            json!([{ "op": "delete", "from": at, "to": at + 1, "tracks": [item] }]).to_string();
        self.send_change(
                self.req(
                    Method::POST,
                    &format!("/users/{uid}/playlists/{kind}/change-relative"),
                )
                .form(&[
                    ("kind", kind),
                    ("revision", revision.as_str()),
                    ("diff", diff.as_str()),
                ]),
        )
    }

    /// Название (`name`) или описание (`description`) плейлиста.
    pub fn set_playlist_field(&self, uid: &str, kind: &str, field: &str, value: &str) -> Res<()> {
        self.send_change(
                self.req(
                    Method::POST,
                    &format!("/users/{uid}/playlists/{kind}/{field}"),
                )
                .query(&[("value", value)]),
        )
    }

    pub fn delete_playlist(&self, uid: &str, kind: &str) -> Res<()> {
        self.send_change(self.req(
            Method::POST,
            &format!("/users/{uid}/playlists/{kind}/delete"),
        ))
    }

    fn playlist_cover_body(file: &str, boundary: &str) -> Res<Vec<u8>> {
        use std::io::Read;
        let mut image = std::fs::File::open(file).map_err(|e| e.to_string())?;
        let info = image.metadata().map_err(|e| e.to_string())?;
        if !info.is_file() || info.len() == 0 {
            return Err("нет данных изображения".into());
        }
        if info.len() > 20_000_000 {
            return Err("файл больше 20 МБ".into());
        }
        let mime = if file.to_lowercase().ends_with(".png") {
            "image/png"
        } else {
            "image/jpeg"
        };
        let name = file
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("cover.jpg")
            .replace(['"', '\r', '\n'], "");
        let start = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"{name}\"\r\nContent-Type: {mime}\r\n\r\n");
        let end = format!("\r\n--{boundary}--\r\n");
        let mut body = Vec::with_capacity(start.len() + info.len() as usize + end.len());
        body.extend_from_slice(start.as_bytes());
        body.resize(body.len() + info.len() as usize, 0);
        image
            .read_exact(&mut body[start.len()..])
            .map_err(|e| e.to_string())?;
        if image.read(&mut [0]).map_err(|e| e.to_string())? != 0 {
            return Err("файл изменился при чтении".into());
        }
        body.extend_from_slice(end.as_bytes());
        Ok(body)
    }

    /// Загружает обложку (поле формы `image`, как у оригинала), возвращает адрес новой.
    pub fn upload_playlist_cover(&self, uid: &str, kind: &str, file: &str) -> Res<String> {
        let boundary = format!("----yml{:x}", now().as_nanos());
        let body = Self::playlist_cover_body(file, &boundary)?;
        let v = self.send(
            self.req(Method::POST, &format!("/users/{uid}/playlists/{kind}/cover/upload"))
                .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
                .body(body),
        )?;
        Ok(v.pointer("/cover/uri").and_then(|u| u.as_str()).unwrap_or("").to_string())
    }

    #[cfg(test)]
    pub fn lyrics(&self, track: &Track) -> Res<Lyrics> {
        self.lyrics_with(track, &Load::default())
    }

    pub(crate) fn lyrics_with(&self, track: &Track, load: &Load) -> Res<Lyrics> {
        if let Some(lyrics) = crate::anticensor::lyrics(&track.id) { return Ok(lyrics); }
        if load.cancelled() { return Err("Загрузка отменена".into()); }
        let result = if track.lyrics || !crate::anticensor::enabled() {
            self.service_lyrics(&track.id, load)
        } else {
            Ok(Lyrics::default())
        };
        if let Ok(lyrics) = &result {
            if !load.cancelled() && lyrics.synced.is_empty() && lyrics.text.iter().all(|line| line.trim().is_empty()) {
                if let Some(fallback) = crate::anticensor::public_lyrics(track) { return Ok(fallback); }
            }
        }
        result
    }

    fn service_lyrics(&self, track_id: &str, load: &Load) -> Res<Lyrics> {
        let mut failure = None;
        for format in ["LRC", "TEXT"] {
            if load.cancelled() { return Err("Загрузка отменена".into()); }
            match self.lyric_format(track_id, format, load) {
                Ok(Some(lyrics)) => return Ok(lyrics),
                Ok(None) => {}
                Err(e) => failure = Some(e),
            }
        }
        failure.map_or_else(|| Ok(Lyrics::default()), Err)
    }

    fn lyric_format(&self, track_id: &str, format: &str, load: &Load) -> Res<Option<Lyrics>> {
        let ts = now().as_secs().to_string();
        let sg = sign(&format!("{track_id}{ts}"))?;
        let query = [("format", format), ("timeStamp", ts.as_str()), ("sign", sg.as_str())];
        let req = self.req(Method::GET, &format!("/tracks/{track_id}/lyrics")).query(&query);
        let (status, body) = load.metadata(req)?;
        if status == reqwest::StatusCode::NOT_FOUND { return Ok(None); }
        let v = Self::parse_result(status, &body)?;
        let url = v.get("downloadUrl").and_then(|u| u.as_str()).ok_or("нет ссылки на текст")?;
        let (status, text) = load.response_text(self.http.get(url), 512 << 10)?;
        if !status.is_success() { return Err(format!("текст: HTTP {status}")); }
        let mut out = Lyrics::default();
        if format == "LRC" {
            out.synced = parse_lrc(&text);
            if out.synced.is_empty() { return Ok(None); }
        } else {
            let text = text.trim_start_matches('\u{feff}');
            if text.trim().is_empty() { return Ok(None); }
            if text.lines().count() > 8192 { return Err("Слишком длинный текст".into()); }
            out.text = text.lines().map(|l| l.trim_end().to_string()).collect();
        }
        out.writers = v
            .get("writers")
            .and_then(|w| w.as_array())
            .map(|w| w.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", "))
            .unwrap_or_default();
        out.source = v.pointer("/major/prettyName").and_then(|m| m.as_str()).unwrap_or("").to_string();
        Ok(Some(out))
    }

    // ---------- аудио ----------

    fn stream_get(&self, path: &str, query: &[(&str, &str)], load: &Load) -> Res<Value> {
        let (status, text) = load.metadata(self.req(Method::GET, path).query(query))?;
        Self::parse_result(status, &text)
    }

    /// Прямая ссылка на аудио: сначала download-info (mp3 до 320), потом get-file-info.
    pub fn stream_url(&self, track_id: &str, load: &Load) -> Res<String> {
        match self.stream_url_legacy(track_id, load) {
            Ok(u) => Ok(u),
            Err(e) if load.cancelled() => Err(e),
            Err(e1) => self
                .file_info(track_id, "nq", "mp3,aac,he-aac", load)
                .map(|(_, u)| u)
                .map_err(|e2| format!("download-info: {e1}; get-file-info: {e2}")),
        }
    }

    /// Lossless без шифрования есть только как FLAC в MP4. None — у трека нет FLAC.
    pub fn flac_url(&self, track_id: &str, load: &Load) -> Res<Option<String>> {
        let (codec, url) = self.file_info(track_id, "lossless", "flac-mp4,flac", load)?;
        Ok(codec.starts_with("flac").then_some(url))
    }

    fn stream_url_legacy(&self, track_id: &str, load: &Load) -> Res<String> {
        let v = self.stream_get(&format!("/tracks/{track_id}/download-info"), &[], load)?;
        let arr = v.as_array().ok_or("пустой download-info")?;
        let key = |x: &&Value| {
            (
                !x.get("preview").and_then(|p| p.as_bool()).unwrap_or(false),
                x.get("bitrateInKbps").and_then(|b| b.as_u64()).unwrap_or(0),
            )
        };
let mp3 = || arr.iter().filter(|x| x.get("codec").and_then(|c| c.as_str()) == Some("mp3"));
        let full = |x: &&Value| !x.get("preview").and_then(|p| p.as_bool()).unwrap_or(false);
        let bitrate = |x: &&Value| x.get("bitrateInKbps").and_then(|b| b.as_u64()).unwrap_or(0);
        let pick = match QUALITY.load(std::sync::atomic::Ordering::Relaxed) {
            2 => mp3().filter(full).min_by_key(bitrate),
            1 => mp3().filter(full).filter(|x| bitrate(x) <= 192).max_by_key(bitrate),
            _ => None,
        }
        .or_else(|| mp3().max_by_key(key))
        .or_else(|| arr.iter().max_by_key(key))
        .ok_or("нет вариантов загрузки")?;
        let info_url = pick.get("downloadInfoUrl").and_then(|u| u.as_str()).ok_or("нет downloadInfoUrl")?;
        if !reqwest::Url::parse(info_url).is_ok_and(|u| token_allowed(&u)) {
            return Err("download-info: адрес не на сервере Яндекса".into());
        }
        let (status, xml) = load.metadata(self.req(Method::GET, info_url))?;
        if !status.is_success() {
            return Err(format!("download-info HTTP {status}"));
        }
        let host = xml_tag(&xml, "host")?;
        let path = xml_tag(&xml, "path")?;
        let ts = xml_tag(&xml, "ts")?;
        let sg = xml_tag(&xml, "s")?;
        let digest = Md5::digest(format!("{MP3_SALT}{}{sg}", path.get(1..).unwrap_or("")).as_bytes());
        let hash: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        Ok(format!("https://{host}/get-mp3/{hash}/{ts}{path}"))
    }

    /// Кодек и ссылка из get-file-info.
    fn file_info(&self, track_id: &str, quality: &str, codecs: &str, load: &Load) -> Res<(String, String)> {
        let ts = now().as_secs().to_string();
        let transports = "raw";
        let mut sg = sign(&format!("{ts}{track_id}{quality}{codecs}{transports}").replace(',', ""))?;
        sg.pop();
        let v = self.stream_get(
            "/get-file-info",
            &[
                ("ts", ts.as_str()),
                ("trackId", track_id),
                ("quality", quality),
                ("codecs", codecs),
                ("transports", transports),
                ("sign", sg.as_str()),
            ],
            load,
        )?;
        let di = v.get("downloadInfo").ok_or("нет downloadInfo")?;
        let url = di
            .get("url")
            .and_then(|u| u.as_str())
            .or_else(|| di.get("urls")?.get(0)?.as_str())
            .ok_or("нет url в downloadInfo")?;
        Ok((str_of(di, "codec"), url.to_string()))
    }

    #[cfg(test)]
    pub fn fetch_bytes(&self, url: &str) -> Res<Vec<u8>> {
        let resp = self.http.get(url).send().map_err(|e| format!("сеть: {}", crate::config::chain(&e)))?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        resp.bytes().map(|b| b.to_vec()).map_err(|e| format!("сеть: {}", crate::config::chain(&e)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_status_and_shared_wave_do_not_accept_invalid_successful_replies() {
        for (status, reply, expected) in [
            (401, "{}", 0),
            (403, "{}", 1),
            (503, "{}", 2),
            (200, r#"{"result":{"account":{"uid":"  "}}}"#, 0),
            (
                200,
                r#"{"result":{"account":{"uid":42},"plus":{"hasPlus":true}}}"#,
                3,
            ),
        ] {
            let server = crate::test_server::Server::new();
            let api = server.api();
            let task = std::thread::spawn(move || api.account());
            let req = server.request();
            assert_eq!(req.path, "/account/status");
            req.respond(status, reply);
            match task.join().unwrap() {
                Err(AccountError::Unauthorized) => assert_eq!(expected, 0),
                Err(AccountError::Forbidden) => assert_eq!(expected, 1),
                Err(AccountError::Unavailable(_)) => assert_eq!(expected, 2),
                Ok(account) => {
                    assert_eq!(expected, 3);
                    assert_eq!(account.uid, "42");
                    assert!(account.has_plus);
                }
            }
        }
        for (reply, accepted) in [
            (r#"{"id":"room"}"#, true),
            (r#"{"result":{"id":"room"}}"#, true),
            (
                r#"{"error":{"name":"denied"},"result":{"id":"room"}}"#,
                false,
            ),
            (r#"{"result":{"id":"room","success":false}}"#, false),
        ] {
            let server = crate::test_server::Server::new();
            let api = server.api();
            let task = std::thread::spawn(move || api.join_wave_room("room"));
            let req = server.request();
            assert_eq!(req.path, "/wave/rooms/room/enter");
            req.respond(200, reply);
            assert_eq!(task.join().unwrap().is_ok(), accepted);
            server.assert_idle();
        }
    }

    #[test]
    fn large_like_rows_decode_only_their_ids_in_server_order() {
        let server = crate::test_server::Server::new();
        let api = server.api();
        let reader = std::thread::spawn(move || {
            let load = Load::default();
            let tracks = api.liked_ids("42", &load).unwrap();
            let albums = load.wait(api.liked_album_ids("42")).unwrap();
            let playlists = load.wait(api.liked_playlist_keys("42")).unwrap();
            let error = api.liked_ids("42", &load).unwrap_err();
            (tracks, albums, playlists, error)
        });
        server.request().respond(200,r#"{"result":{"library":{"tracks":[{"id":"1000"},{"id":7,"nested":[[1,2],null]},{"id":1000},null,{"id":false},{}]}}}"#);
        server.request().respond(
            200,
            r#"{"result":[{"id":7},{"album":{"id":"9"}},null,{"id":"10","album":{"id":11}}]}"#,
        );
        server.request().respond(200,r#"{"result":[{"playlist":{"uid":"88","kind":7,"owner":{"uid":17}}},null,{"playlist":{"owner":{"uid":32},"kind":"5"}},{"playlist":{"uid":8}},{}]}"#);
        server
            .request()
            .respond(403, r#"{"error":{"name":"denied"}}"#);
        let (tracks, albums, playlists, error) = reader.join().unwrap();
        assert_eq!(tracks, ["1000", "7", "1000"]);
        assert_eq!(albums, ["7", "9", "10"]);
        assert_eq!(playlists, ["playlist:88:7", "playlist:32:5"]);
        assert!(error.contains("403"));
        server.assert_idle();
    }

    #[test]
    fn favorite_artist_pages_count_raw_rows_and_stop_on_a_repeated_page() {
        let server = crate::test_server::Server::new();
        let api = server.api();
        let reader = std::thread::spawn(move || api.liked_artists("42", &Load::default()).unwrap());
        for page in 0..3 {
            let request = server.request();
            assert!(request.path.contains(&format!("page={page}&pageSize=100")));
            let start = page.min(1) * 100;
            let mut data = (start..start + 100)
                .map(|id| json!({"id":id,"name":"A"}))
                .collect::<Vec<_>>();
            if page == 0 {
                data[3] = Value::Null;
            }
            request.respond(200, &json!({"result":{"artists":data}}).to_string());
        }
        let artists = reader.join().unwrap();
        assert_eq!(artists.len(), 199);
        assert_eq!(artists.last().unwrap().id, "199");
        server.assert_idle();
    }

    #[test]
    fn favorite_playlists_and_albums_do_not_wait_for_artists() {
        let server = crate::test_server::Server::new();
        let api = server.api();
        let (send, recv) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            api.entity_likes("42", &Load::default(), |kind, values| {
                send.send((kind, values.unwrap())).unwrap();
            })
        });
        let mut delayed = None;
        for r in (0..3).map(|_| server.request()).collect::<Vec<_>>() {
            if r.path.contains("/artists/") {
                delayed = Some(r);
            } else if r.path.contains("/playlists") {
                r.respond(
                    200,
                    r#"{"result":[{"playlist":{"owner":{"uid":17},"kind":"3"}}]}"#,
                );
            } else {
                r.respond(200, r#"{"result":[{"id":"456"}]}"#);
            }
        }
        let next = || recv.recv_timeout(Duration::from_secs(8)).unwrap();
        let mut pairs = [next(), next()];
        pairs.sort();
        assert_eq!(pairs[0], ("albums", vec!["456".into()]));
        assert_eq!(pairs[1], ("playlists", vec!["playlist:17:3".into()]));
        delayed
            .unwrap()
            .respond(200, r#"{"result":{"artists":[{"id":84}]}}"#);
        assert_eq!(next(), ("artists", vec!["84".into()]));
        thread.join().unwrap().unwrap();
        server.assert_idle();
    }

    #[test]
    fn lrc() {
        let l = parse_lrc("[00:04.64] Uh, check\n[00:05.99] \n[01:15.26] Are you listening?\n[01:20.00]");
        assert_eq!(l.len(), 3);
        assert!((l[2].from - 75.26).abs() < 0.01);
        assert_eq!(l[2].to, Some(80.0));
        assert_eq!(l[0].to, Some(5.99));
        assert_eq!(l[1].text, "");
    }


    #[test]
    fn lrc_orders_all_timestamps_drops_invalid_times_and_retains_distinct_parallel_lines() {
        let l = parse_lrc("\u{feff}[00:08.020] [00:01.26]A\n[00:05,40]B\n[00:05:40]B\n[00:05.4]C\n[00:06]\n[00:12.5]\n[00:NaN]N\n[00:inf]I\n[-1:22]D\n[00:64]Z\n[ar:test]");
        assert_eq!(l, vec![
            SyncLine { from:1.26,to:Some(5.4), text:"A".into() },
            SyncLine { from:5.4,to:Some(6.0), text:"B\nC".into() },
            SyncLine { from:8.02,to:Some(12.5), text:"A".into() },
        ]);
        assert!(parse_lrc("[00:03.20]  \n[00:09]").is_empty());
        let expanded=format!("{}{}", "[00:00]".repeat(4096), "a".repeat(1024));
        assert!(parse_lrc(&expanded).is_empty());
    }

    #[test]
    fn pic_size() {
        assert_eq!(pic("avatars.yandex.net/a/%%", 200), "https://avatars.yandex.net/a/200x200");
    }
}
