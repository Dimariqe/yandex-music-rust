use super::{
    check_envelope, parse_album, parse_artist, parse_playlist, parse_track, Album, Api, Artist,
    Playlist, Res, Search, Track,
};
use serde::de::{Error, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

type Response = (reqwest::StatusCode, String);

struct Record(Value);

impl<'de> Deserialize<'de> for Record {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> Visitor<'de> for Object {
            type Value = Record;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("объект каталога")
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(Record(Value::Null))
            }
            fn visit_bool<E: Error>(self, _: bool) -> Result<Self::Value, E> {
                self.visit_unit()
            }
            fn visit_i64<E: Error>(self, _: i64) -> Result<Self::Value, E> {
                self.visit_unit()
            }
            fn visit_u64<E: Error>(self, _: u64) -> Result<Self::Value, E> {
                self.visit_unit()
            }
            fn visit_f64<E: Error>(self, _: f64) -> Result<Self::Value, E> {
                self.visit_unit()
            }
            fn visit_str<E: Error>(self, _: &str) -> Result<Self::Value, E> {
                self.visit_unit()
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                self.visit_unit()
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut row = serde_json::Map::new();
                while let Some(k) = map.next_key::<String>()? {
                    if k == "tracks" {
                        map.next_value::<IgnoredAny>()?;
                    } else {
                        row.insert(k, map.next_value()?);
                    }
                }
                Ok(Record(Value::Object(row)))
            }
        }
        d.deserialize_any(Object)
    }
}

trait Item: Sized {
    const PARSE: fn(&Value) -> Option<Self>;
}

impl Item for Track {
    const PARSE: fn(&Value) -> Option<Self> = parse_track;
}

impl Item for Artist {
    const PARSE: fn(&Value) -> Option<Self> = parse_artist;
}

impl Item for Album {
    const PARSE: fn(&Value) -> Option<Self> = parse_album;
}

impl Item for Playlist {
    const PARSE: fn(&Value) -> Option<Self> = parse_playlist;
}

struct Page<T> {
    items: Vec<T>,
    received: usize,
}

impl<'de, T: Item> Visitor<'de> for Page<T> {
    type Value = Self;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("список")
    }
    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<Self, A::Error> {
        while let Some(record) = seq.next_element::<Record>()? {
            self.received += 1;
            if let Some(item) = T::PARSE(&record.0) {
                self.items.push(item);
            }
        }
        Ok(self)
    }
}

impl<'de, T: Item> Deserialize<'de> for Page<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_seq(Self {
            items: Vec::new(),
            received: 0,
        })
    }
}

#[derive(Deserialize)]
struct SearchSection<T> {
    results: Option<T>,
}

type Hits<T> = Option<SearchSection<Page<T>>>;

#[derive(Deserialize)]
struct SearchResult {
    tracks: Hits<Track>,
    artists: Hits<Artist>,
    albums: Hits<Album>,
    playlists: Hits<Playlist>,
    error: Option<Value>,
    success: Option<Value>,
    ok: Option<Value>,
}

impl SearchResult {
    fn into_search(self) -> Res<Search> {
        fn items<T>(section: Hits<T>) -> Vec<T> {
            section
                .and_then(|s| s.results)
                .map(|r| r.items)
                .unwrap_or_default()
        }
        check_envelope(self.error.as_ref(), self.ok.as_ref(), self.success.as_ref())?;
        Ok(Search {
            tracks: items(self.tracks),
            artists: items(self.artists),
            albums: items(self.albums),
            playlists: items(self.playlists),
        })
    }
}

pub(super) fn search(response: Response) -> Res<Search> {
    Api::typed_result::<SearchResult>(response)?.into_search()
}

pub(super) fn playlists(response: Response) -> Res<Vec<Playlist>> {
    Ok(Api::typed_result::<Page<Playlist>>(response)?.items)
}

pub(super) fn track_list(response: Response, enabled: bool) -> Res<Vec<Track>> {
    if !enabled {
        return Ok(Api::typed_result::<Page<Track>>(response)?.items);
    }
    struct Listed(Track);
    impl Item for Listed {
        const PARSE: fn(&Value) -> Option<Self> =
            |row| crate::anticensor::list_track(row, true).map(Listed);
    }
    Ok(Api::typed_result::<Page<Listed>>(response)?
        .items
        .into_iter()
        .map(|t| t.0)
        .collect())
}

pub(super) fn artist_tracks(
    mut fetch: impl FnMut(usize, usize) -> Res<Response>,
) -> Res<Vec<Track>> {
    #[derive(Deserialize)]
    struct Tracks {
        tracks: Page<Track>,
        pager: Option<Value>,
        error: Option<Value>,
        ok: Option<Value>,
        success: Option<Value>,
    }

    const SIZE: usize = 100;
    let mut out: Vec<Track> = Vec::new();
    let mut received = 0;
    let mut previous = None;
    for page in 0..10 {
        let data: Tracks = Api::typed_result(fetch(page, SIZE)?)?;
        check_envelope(data.error.as_ref(), data.ok.as_ref(), data.success.as_ref())?;
        let rows = data.tracks;
        if rows.received == 0 {
            break;
        }
        if let Some((start, count)) = previous {
            if count == rows.received && !rows.items.is_empty() && out[start..] == rows.items {
                break;
            }
        }
        previous = Some((out.len(), rows.received));
        received += rows.received;
        out.extend(rows.items);
        let count = |key: &str| {
            let value = data.pager.as_ref()?.get(key)?;
            value
                .as_u64()
                .or_else(|| value.as_str()?.parse().ok())
                .and_then(|n| usize::try_from(n).ok())
        };
        let page_size = count("perPage").filter(|p| *p > 0).unwrap_or(SIZE);
        if count("total")
            .filter(|n| *n > 0)
            .map_or(rows.received < page_size, |n| received >= n)
        {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn response(result: Value) -> Response {
        (
            reqwest::StatusCode::OK,
            json!({"result":result}).to_string(),
        )
    }

    #[test]
    fn search_keeps_duplicates_and_ignores_invalid_rows_and_embedded_songs() {
        let hit = json!({"id":7,"title":"A","artists":[{"name":"Name","id":9}],"albums":[{"id":"11","title":"B","trackPosition":{"index":2}}],"contentWarning":"explicit"});
        let list = json!({"kind":3,"owner":{"uid":15,"login":"user"},"title":"C","tracks":[{"id":10}],"cover":{"itemsUri":["a","b"]}});
        let tracks = json!([null,42,-5,true,0.3,["invalid"],"bad",hit,{"id":10,"available":false,"title":"D"},{"id":100,"type":"ad","title":"Z"},hit]);
        let result = search(response(json!({
            "tracks":{"results":tracks},
            "artists":{"results":[{"id":9,"name":"Name"}]},
            "albums":{"results":[null,{"id":"11","title":"B","year":2024}]},
            "playlists":{"results":[list,42,list]},
            "ignored":[{}]
        })))
        .unwrap();
        assert_eq!(result.tracks, vec![parse_track(&hit).unwrap(); 2]);
        assert_eq!(result.artists[0].name, "Name");
        assert_eq!(result.albums[0].year, Some(2024));
        assert_eq!(result.playlists.len(), 2);
        assert_eq!(result.playlists[0].covers, ["a", "b"]);
        assert_eq!(result.playlists[1].uid, "15");
        let lists = playlists(response(json!([list, null, "bad", list]))).unwrap();
        assert_eq!(lists.len(), 2);
        assert_eq!(lists[0].login, "user");
        assert_eq!(
            track_list(response(tracks.clone()), false).unwrap(),
            result.tracks
        );
        let empty = search(response(
            json!({"tracks":null,"albums":{},"artists":{"results":null}}),
        ))
        .unwrap();
        assert!(empty.tracks.is_empty() && empty.albums.is_empty() && empty.artists.is_empty());
        assert!(playlists(response(json!({}))).is_err());
        assert!(search(response(
            json!({"tracks":{"results":[hit]},"error":"denied"})
        ))
        .is_err());
    }

    #[test]
    fn catalog_keeps_cutouts_text_and_colors_when_some_fields_are_missing() {
        for kind in [
            "AD",
            "AdVerT",
            "Advertisement",
            "AUDIO-Ad",
            "audio_ad",
            "AudioAd",
            "Preroll",
            "MidRoll",
            "postRoll",
        ] {
            assert!(super::super::advertised(&json!({"contentType":kind})));
        }
        let row = json!({
            "id":12,"title":"A","contentType":"music","trackType":"radio", "cutoutCover":{"uri":"https://invalid.invalid/skip"},
            "artists":[{"name":"","id":7,"cutoutCover":{"uri":"//avatars.yandex.net/example/%%"}},null,{"name":"Иван"}, {"id":9,"name":"É"}, {"name":"🎧"},{"name":"C"}],
            "albums":[{"id":"14","trackPosition":{"index":2}}],
            "derivedColors":{"average":"#21f089"},
            "cover":{"uri":"A"},
            "labels":[{"name":"L"}]
        });
        let track = parse_track(&row).unwrap();
        assert_eq!(track.artists, ", Иван, É, 🎧, C");
        assert_eq!(track.color, Some([33, 240, 137]));
        assert_eq!(track.position, Some(2));
        assert_eq!(
            track.wave_cutout.as_deref(),
            Some("https://avatars.yandex.net/example/orig")
        );
        let album = parse_album(&row).unwrap();
        assert_eq!(album.label, "L");
        assert_eq!(album.cover.as_deref(), Some("A"));
        assert_eq!(album.artist_list, track.artist_list);
        let tracks = track_list(response(json!([row])), true).unwrap();
        assert_eq!(tracks, [track]);
    }

    #[test]
    fn artist_pages_count_unavailable_rows_and_keep_the_next_page() {
        let mut calls = 0;
        let tracks = artist_tracks(|page, size| {
            assert_eq!(size, 100);
            calls += 1;
            let tracks = match page {
                0 => {
                    json!([{"id":1,"title":"A","available":false},{"id":2,"title":"B","isAd":true}])
                }
                1 => json!([{"id":3,"title":"C"},null]),
                2 => json!([{"id":3,"title":"D"},{"id":4,"title":"E"}]),
                _ => panic!(),
            };
            Ok(response(json!({"tracks":tracks,"pager":{"total":"6"}})))
        })
        .unwrap();
        assert_eq!(calls, 3);
        assert_eq!(
            tracks.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(),
            ["C", "D", "E"]
        );
    }

    #[test]
    fn artist_pages_without_totals_stop_at_the_last_or_repeated_page() {
        for repeated in [false, true] {
            let mut calls = 0;
            let tracks = artist_tracks(|page, _| {
                calls += 1;
                assert!(page < 2);
                let tracks = if repeated || page == 0 {
                    json!([{"id":1,"title":"A"},{"id":2,"title":"B"}])
                } else {
                    json!([{"id":3,"title":"C"}])
                };
                Ok(response(json!({"tracks":tracks,"pager":{"perPage":2}})))
            })
            .unwrap();
            assert_eq!(calls, 2);
            assert_eq!(tracks.len(), if repeated { 2 } else { 3 });
        }
        let failed = artist_tracks(|_, _| Ok(response(json!({"tracks":[],"success":false}))));
        assert!(failed.is_err());
    }
}
