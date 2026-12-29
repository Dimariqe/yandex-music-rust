//! История прослушиваний: дни, в каждом — откуда слушали и какие треки.

use crate::api::{hex_color, parse_album, parse_artist, parse_playlist, parse_track, str_of, Api, Res, Track};
use crate::landing::MONTHS;
use chrono::{Datelike, NaiveDate};
use serde_json::{json, Value};
use std::collections::HashMap;

pub struct Day {
    /// "2026-11-21"
    pub date: String,
    pub groups: Vec<Group>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Wave,
    Album,
    Playlist,
    Artist,
    Other,
}

pub struct Group {
    pub kind: Kind,
    /// `album:<id>`, `playlist:<uid>:<kind>`, `artist:<id>`, у волны — станция.
    pub target: String,
    pub title: String,
    pub subtitle: String,
    pub cover: Option<String>,
    pub bg: Option<[u8; 3]>,
    pub tracks: std::sync::Arc<[Track]>,
}

/// Больше оригинал не показывает.
const MAX_TRACKS: usize = 1000;

type Id = (String, String);
type Models<'a> = HashMap<Id, Option<std::borrow::Cow<'a, Value>>>;

pub fn load(api: &Api, load: &crate::stream::Load) -> Res<Vec<Day>> {
    let mut v = api.landing_data("/music-history?fullModelsCount=50", load)?;
    trim(&mut v);
    let (models, error) = fill(api, &v, load)?;
    let days = parse(&v, &models);
    if let Some(error) = error {
        if days.is_empty() {
            return Err(error);
        }
        crate::config::log(format!("история: {error}"));
    }
    Ok(days)
}

fn arr<'a>(v: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    v.get(key).and_then(|a| a.as_array()).into_iter().flatten()
}

fn arr_mut<'a>(v: &'a mut Value, key: &str) -> impl Iterator<Item = &'a mut Value> {
    v.get_mut(key).and_then(|a| a.as_array_mut()).into_iter().flatten()
}

fn trim(v: &mut Value) {
    let mut left = MAX_TRACKS;
    for tab in arr_mut(v, "historyTabs") {
        for it in arr_mut(tab, "items") {
            if let Some(t) = it.get_mut("tracks").and_then(|t| t.as_array_mut()) {
                t.truncate(left);
                left -= t.len();
            }
        }
    }
}

/// Контексты и треки дня по очереди.
fn each(v: &Value) -> impl Iterator<Item = &Value> {
    arr(v, "historyTabs")
        .flat_map(|tab| arr(tab, "items"))
        .filter(|item| arr(item, "tracks").next().is_some())
        .flat_map(|item| item.get("context").into_iter().chain(arr(item, "tracks")))
}

fn key(it: &Value) -> Option<Id> {
    let kind = it.get("type")?.as_str()?.to_owned();
    let mut id = std::borrow::Cow::Borrowed(it.pointer("/data/itemId")?);
    let normalize = |v: &mut Value| {
        if let Some(n) = v.as_u64() {
            *v = Value::String(n.to_string());
        }
    };
    if id.is_null() {
        return None;
    }
    if id.is_u64() {
        normalize(id.to_mut());
    }
    if id.is_object() {
        for name in ["trackId", "albumId", "artistId", "uid", "kind", "id"] {
            if id.get(name).is_some_and(Value::is_u64) {
                normalize(&mut id.to_mut()[name]);
            }
        }
    }
    Some((kind, id.to_string()))
}

fn inline(it: &Value) -> Option<&Value> {
    it.pointer("/data/fullModel")
        .filter(|v| v.as_object().is_some_and(|o| !o.is_empty()))
}

fn model<'a>(it: &'a Value, models: &'a Models<'_>) -> Option<&'a Value> {
    inline(it).or_else(|| models.get(&key(it)?)?.as_deref())
}

/// Полные данные сервер присылает только для первых треков, остальное — запросом items.
async fn page(api: &Api, items: &[&Value]) -> Result<Value, (Option<reqwest::StatusCode>, String)> {
    let ids = items
        .iter()
        .map(|it| json!({"type":it.get("type"),"data":{"itemId":it.pointer("/data/itemId")}}))
        .collect();
    let mut body = json!({});
    body["items"] = Value::Array(ids);
    let reply = api.history_items(&body).await?;
    if !reply["items"].is_array() {
        return Err((None, "Нет данных истории".into()));
    }
    Ok(reply)
}

fn merge(models: &mut Models<'_>, mut reply: Value) {
    for it in arr_mut(&mut reply, "items") {
        let Some(slot) = key(it).and_then(|id| models.get_mut(&id)) else {
            continue;
        };
        if let Some(full) = it.pointer_mut("/data/fullModel").filter(|f| f.is_object()) {
            slot.get_or_insert_with(|| std::borrow::Cow::Owned(full.take()));
        }
    }
}

fn fill<'a>(
    api: &Api,
    v: &'a Value,
    load: &crate::stream::Load,
) -> Res<(Models<'a>, Option<String>)> {
    use std::borrow::Cow;
    let mut models = HashMap::new();
    for it in each(v) {
        if let Some(full) = inline(it) {
            if let Some(k) = key(it) {
                models.insert(k, Some(Cow::Borrowed(full)));
            }
        }
    }
    let mut want = Vec::new();
    for it in each(v) {
        if inline(it).is_some() {
            continue;
        }
        let Some(k) = key(it) else { continue };
        if let std::collections::hash_map::Entry::Vacant(slot) = models.entry(k) {
            slot.insert(None);
            want.push(it);
        }
    }
    let mut error = None;
    let mut retry = None;
    let mut received = 0;
    for pair in want.chunks(400) {
        let (first, second) = pair.split_at(pair.len().min(200));
        let replies = load.wait(async {
            Ok(if second.is_empty() {
                [Some(page(api, first).await), None]
            } else {
                let (a, b) = futures_lite::future::zip(page(api, first), page(api, second)).await;
                [Some(a), Some(b)]
            })
        })?;
        let mut stop = false;
        let prior = received;
        for (result, items) in replies.into_iter().flatten().zip([first, second]) {
            match result {
                Ok(data) => {
                    received += 1;
                    merge(&mut models, data);
                }
                Err((status, e)) => match status.map(|s| s.as_u16()) {
                    Some(401 | 403 | 429) => {
                        stop = true;
                        error = Some(e);
                    }
                    Some(502..=504) if retry.is_none() => retry = Some((items, e)),
                    _ => error = Some(e),
                },
            }
        }
        if stop || received == prior && !second.is_empty() {
            return Ok((models, error.or_else(|| retry.map(|(_, e)| e))));
        }
    }
    if let Some((items, e)) = retry {
        if received > 0 {
            match load.wait(async { Ok(page(api, items).await) })? {
                Ok(data) => merge(&mut models, data),
                Err((_, e)) => error = Some(e),
            }
        } else {
            error = Some(e);
        }
    }
    Ok((models, error))
}

fn parse(v: &Value, models: &Models<'_>) -> Vec<Day> {
    arr(v, "historyTabs")
        .map(|tab| Day {
            date: str_of(tab, "date"),
            groups: arr(tab, "items")
                .map(|item| group(item, models))
                .filter(|g| !g.tracks.is_empty())
                .collect(),
        })
        .filter(|d| !d.groups.is_empty())
        .collect()
}

fn group(it: &Value, models: &Models<'_>) -> Group {
    let c = it.get("context").unwrap_or(&Value::Null);
    let fm = model(c, models).unwrap_or(&Value::Null);
    let mut g = Group {
        kind: Kind::Other,
        target: String::new(),
        title: String::new(),
        subtitle: String::new(),
        cover: None,
        bg: None,
        tracks: arr(it, "tracks")
            .filter_map(|t| parse_track(model(t, models)?))
            .collect(),
    };
    match str_of(c, "type").as_str() {
        "wave" => {
            let w = fm.get("wave").unwrap_or(&Value::Null);
            g.kind = Kind::Wave;
            g.target = c.pointer("/data/itemId/seeds/0").and_then(|s| s.as_str()).unwrap_or(crate::api::WAVE).to_string();
            g.title = Some(str_of(w, "title")).filter(|t| !t.is_empty()).unwrap_or_else(|| "Моя волна".into());
            g.subtitle = Some(str_of(w, "header")).filter(|t| !t.is_empty()).unwrap_or_else(|| "Моя волна".into());
            g.cover = fm.get("simpleWaveForegroundImageUrl").and_then(|u| u.as_str()).map(String::from);
            g.bg = hex_color(fm.get("simpleWaveBackgroundColor"));
        }
        "album" => {
            if let Some(a) = fm.get("album").and_then(parse_album) {
                g.kind = Kind::Album;
                g.target = format!("album:{}", a.id);
                g.title = a.title;
                g.cover = a.cover;
                g.subtitle = arr(fm, "artists").map(|a| str_of(a, "name")).collect::<Vec<_>>().join(", ");
            }
        }
        "playlist" => {
            if let Some(p) = fm.get("playlist").and_then(parse_playlist) {
                g.kind = Kind::Playlist;
                g.target = format!("playlist:{}:{}", p.uid, p.kind);
                g.title = p.title;
                g.cover = p.covers.into_iter().next();
                g.subtitle = fm.get("tracksCount").and_then(|n| n.as_u64()).map(crate::net::tracks_word).unwrap_or_default();
            }
        }
        "artist" => {
            if let Some(a) = fm.get("artist").and_then(parse_artist) {
                g.kind = Kind::Artist;
                g.target = format!("artist:{}", a.id);
                g.title = a.name;
                g.cover = a.cover;
            }
        }
        _ => {}
    }
    g
}

/// Вкладка и заголовок дня: «Вчера» и «Вчера, 20 ноября», дальше просто «16 ноября».
pub fn day_titles(date: &str, today: NaiveDate) -> (String, String) {
    let Ok(d) = NaiveDate::parse_from_str(date, "%Y-%m-%d") else { return (date.into(), date.into()) };
    let mut full = format!("{} {}", d.day(), MONTHS[d.month0() as usize]);
    if d.year() != today.year() {
        full = format!("{full} {}", d.year());
    }
    let near = match (today - d).num_days() {
        0 => "Сегодня",
        1 => "Вчера",
        2 => "Позавчера",
        _ => return (full.clone(), full),
    };
    (near.into(), format!("{near}, {full}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_server::{Request, Server};

    fn track(id: usize, album: usize) -> Value {
        json!({"type":"track","data":{"itemId":{"trackId":id.to_string(),"albumId":album.to_string()}}})
    }

    fn send_history(server: &Server, tracks: Vec<Value>) {
        let request = server.request();
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/music-history?fullModelsCount=50");
        request.respond(
            200,
            &json!({"historyTabs":[{"date":"2026-03-16","items":[{"tracks":tracks}]}]}).to_string(),
        );
    }

    fn batch(request: &Request) -> Vec<Value> {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/music-history/items");
        serde_json::from_str::<Value>(&request.body).unwrap()["items"]
            .as_array()
            .unwrap()
            .clone()
    }

    fn reply(request: Request, items: &[Value]) {
        let mut rows = Vec::new();
        for row in items.iter().rev() {
            let id = row["data"]["itemId"]["trackId"]
                .as_str()
                .unwrap()
                .parse::<usize>()
                .unwrap();
            let album = row["data"]["itemId"]["albumId"]
                .as_str()
                .unwrap()
                .parse::<usize>()
                .unwrap();
            rows.push(json!({"type":"track","data":{"itemId":{"trackId":id,"albumId":album},"fullModel":{"id":id,"title":"row","albums":[{"id":album}]}}}));
        }
        request.respond(200, &json!({"result":{"items":rows}}).to_string());
    }

    #[test]
    fn history_reuses_complete_rows_and_keeps_distinct_albums_and_repeats() {
        let server = Server::new();
        let api = server.api();
        let run = std::thread::spawn(move || load(&api, &Default::default()));
        let mut same = track(5, 7);
        same["data"]["fullModel"] = json!({"id":"5","title":"inline","albums":[{"id":7}]});
        let mut missing = track(5, 9);
        missing["data"]["fullModel"] = Value::Null;
        let mut empty = track(8, 7);
        empty["data"]["fullModel"] = json!({});
        send_history(
            &server,
            vec![track(5, 7), missing, empty, same, track(5, 9)],
        );
        let request = server.request();
        let rows = batch(&request);
        assert_eq!(rows, [track(5, 9), track(8, 7)]);
        reply(request, &rows);
        let days = run.join().unwrap().unwrap();
        let tracks = &days[0].groups[0].tracks;
        assert_eq!(
            tracks
                .iter()
                .map(|t| (t.id.as_str(), t.album_id.as_deref().unwrap()))
                .collect::<Vec<_>>(),
            [("5", "7"), ("5", "9"), ("8", "7"), ("5", "7"), ("5", "9")]
        );
        assert_eq!(tracks[0].title, "inline");
        server.assert_idle();
    }

    #[test]
    fn history_loads_two_pages_concurrently_and_retries_only_the_missing_page_once() {
        for recovered in [false, true] {
            let server = Server::new();
            let api = server.api();
            let run = std::thread::spawn(move || load(&api, &Default::default()));
            send_history(&server, (1..=405).map(|id| track(id, 3)).collect());
            let mut first = server.request();
            let mut second = server.request();
            if batch(&first)[0] != track(1, 3) {
                std::mem::swap(&mut first, &mut second);
            }
            let start = batch(&first);
            let missing = batch(&second);
            assert_eq!(start.len(), 200);
            assert_eq!(missing.len(), 200);
            assert_eq!(missing[0], track(201, 3));
            second.respond(503, "{}");
            reply(first, &start);
            let last = server.request();
            let tail = batch(&last);
            assert_eq!(tail.len(), 5);
            reply(last, &tail);
            let retry = server.request();
            assert_eq!(batch(&retry), missing);
            if recovered {
                reply(retry, &missing);
            } else {
                retry.respond(502, "{}");
            }
            let days = run.join().unwrap().unwrap();
            let tracks = &days[0].groups[0].tracks;
            let ids: Vec<_> = (1..=405)
                .filter(|i| recovered || !(201..=400).contains(i))
                .map(|i| i.to_string())
                .collect();
            assert_eq!(
                tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
                ids
            );
            server.assert_idle();
        }
    }

    #[test]
    fn unavailable_history_is_not_an_empty_success_or_a_retry_storm() {
        for status in [401, 403, 429, 503] {
            let server = Server::new();
            let api = server.api();
            let run = std::thread::spawn(move || load(&api, &Default::default()));
            send_history(&server, (1..=405).map(|id| track(id, 3)).collect());
            let first = server.request();
            let second = server.request();
            first.respond(status, "{}");
            second.respond(status, "{}");
            assert!(run.join().unwrap().is_err());
            server.assert_idle();
        }
    }

    #[test]
    fn titles() {
        let today = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        assert_eq!(day_titles("2026-01-01", today), ("Сегодня".into(), "Сегодня, 1 января".into()));
        assert_eq!(day_titles("2025-12-31", today), ("Вчера".into(), "Вчера, 31 декабря 2025".into()));
        assert_eq!(day_titles("2025-12-20", today), ("20 декабря 2025".into(), "20 декабря 2025".into()));
    }

    #[test]
    fn trims_to_limit() {
        let tracks: Vec<Value> = (0..700).map(|i| json!({ "type": "track", "data": { "itemId": { "trackId": i.to_string() } } })).collect();
        let mut v = json!({ "historyTabs": [
            { "date": "2026-01-02", "items": [{ "tracks": tracks }] },
            { "date": "2026-01-01", "items": [{ "tracks": tracks }, { "tracks": tracks }] },
        ]});
        trim(&mut v);
        let n: Vec<usize> = v.pointer("/historyTabs").unwrap().as_array().unwrap().iter()
            .flat_map(|t| t["items"].as_array().unwrap().iter().map(|i| i["tracks"].as_array().unwrap().len()))
            .collect();
        assert_eq!(n, [700, 300, 0]);
    }
}
