use super::*;
use crate::player::TrackSequence;
use slint::{ModelNotify, ModelTracker};
use std::collections::{BTreeMap, HashSet};

#[derive(Default)]
struct Rows {
    tracks: TrackSequence,
    search: String,
    ends: Vec<usize>,
    query: String,
    view: Option<Vec<usize>>,
    cache: BTreeMap<usize, TrackItem>,
}

impl Rows {
    fn index(&self, row: usize) -> Option<usize> {
        match &self.view {
            Some(view) => view.get(row).copied(),
            None => (row < self.tracks.len()).then_some(row),
        }
    }

    fn folded(out: &mut String, value: &str) {
        for ch in value.chars() {
            match ch {
                'ё' | 'Ё' => out.push('е'),
                ch if ch.is_ascii() => out.push(ch.to_ascii_lowercase()),
                'а'..='я' => out.push(ch),
                _ => out.extend(ch.to_lowercase()),
            }
        }
    }

    fn filter(&mut self, text: &str) {
        let mut query = String::with_capacity(text.len());
        for term in text
            .split_whitespace()
            .filter(|p| !matches!(*p, "—" | "–" | "-"))
        {
            if !query.is_empty() {
                query.push(' ');
            }
            Self::folded(&mut query, term);
        }
        if query.is_empty() {
            query.push_str(text.trim());
        }
        if query == self.query {
            return;
        }
        if query.is_empty() {
            self.query.clear();
            self.view = None;
            return;
        }
        if self.ends.is_empty() {
            self.ends.reserve(self.tracks.len() + 1);
            self.ends.push(0);
            for t in self.tracks.iter() {
                for field in [&t.title, &t.artists, &t.version, &t.album_title] {
                    if !field.is_empty() {
                        Self::folded(&mut self.search, field);
                        self.search.push('\n');
                    }
                }
                self.ends.push(self.search.len());
            }
        }
        if query.contains(' ') {
            let exact = (0..self.tracks.len())
                .filter(|&i| self.search[self.ends[i]..self.ends[i + 1]].contains(&query))
                .collect::<Vec<_>>();
            if !exact.is_empty() {
                self.view = Some(exact);
                self.query = query;
                return;
            }
        }
        let mut parts = query.split_whitespace().collect::<Vec<_>>();
        parts.sort_unstable_by_key(|s| std::cmp::Reverse(s.len()));
        let matches = |i: usize| {
            let s = &self.search[self.ends[i]..self.ends[i + 1]];
            parts.iter().all(|part| s.contains(part))
        };
        if let Some(view) = self
            .view
            .as_mut()
            .filter(|_| !self.query.contains(' ') && query.starts_with(&self.query))
        {
            view.retain(|&i| matches(i));
        } else {
            self.view = Some((0..self.tracks.len()).filter(|&i| matches(i)).collect());
        }
        self.query = query;
    }
}

pub(super) struct TrackRows {
    player: Player,
    rows: RefCell<Rows>,
    notify: ModelNotify,
}

impl TrackRows {
    pub fn new(player: Player) -> Self {
        Self {
            player,
            rows: RefCell::default(),
            notify: ModelNotify::default(),
        }
    }

    pub fn replace(&self, tracks: Arc<[Track]>) {
        self.replace_sequence(tracks.into());
    }

    pub fn replace_sequence(&self, tracks: TrackSequence) {
        *self.rows.borrow_mut() = Rows {
            tracks,
            ..Default::default()
        };
    }

    pub fn clear(&self) {
        self.replace(Arc::default());
        self.notify.reset();
    }

    pub fn set_query(&self, text: &str) {
        self.rows.borrow_mut().filter(text);
        self.notify.reset();
    }

    pub fn index(&self, row: usize) -> Option<usize> {
        self.rows.borrow().index(row)
    }

    pub fn position(&self, track: &Track) -> Option<usize> {
        let rows = self.rows.borrow();
        let id = track.id.as_str();
        if let Some(index) = track
            .queue_index
            .filter(|&i| rows.tracks.get(i).is_some_and(|t| t.id == id))
        {
            return match &rows.view {
                Some(view) => view.binary_search(&index).ok(),
                None => Some(index),
            };
        }
        match &rows.view {
            Some(view) => view.iter().position(|&i| rows.tracks[i].id == id),
            None => rows.tracks.iter().position(|t| t.id == id),
        }
    }

    pub fn update_likes(&self, likes: &HashSet<String>) {
        let mut rows = self.rows.borrow_mut();
        let mut changed = Vec::new();
        for (&idx, item) in &mut rows.cache {
            let liked = likes.contains(item.id.as_str());
            if item.liked != liked {
                item.liked = liked;
                changed.push(idx);
            }
        }
        if let Some(view) = &rows.view {
            changed = changed
                .into_iter()
                .filter_map(|i| view.binary_search(&i).ok())
                .collect();
        }
        drop(rows);
        for i in changed {
            self.notify.row_changed(i);
        }
    }
}

impl Model for TrackRows {
    type Data = TrackItem;

    fn row_count(&self) -> usize {
        let rows = self.rows.borrow();
        rows.view.as_ref().map_or(rows.tracks.len(), Vec::len)
    }

    fn row_data(&self, row: usize) -> Option<TrackItem> {
        let mut rows = self.rows.borrow_mut();
        let idx = rows.index(row)?;
        if let Some(item) = rows.cache.get(&idx) {
            return Some(item.clone());
        }
        let item = Ctx::make_track_item(&self.player, &rows.tracks[idx]);
        if rows.cache.len() >= 128 {
            let first = *rows.cache.first_key_value()?.0;
            let last = *rows.cache.last_key_value()?.0;
            if first.abs_diff(idx) > last.abs_diff(idx) {
                rows.cache.pop_first();
            } else {
                rows.cache.pop_last();
            }
        }
        rows.cache.insert(idx, item.clone());
        Some(item)
    }

    fn set_row_data(&self, row: usize, item: TrackItem) {
        if let Some(idx) = self.index(row) {
            self.rows.borrow_mut().cache.insert(idx, item);
            self.notify.row_changed(row);
        }
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}

#[test]
fn filter_keeps_original_indices_and_reuses_the_normalized_index() {
    let tracks = ["Север", "Юг", "Северный ветер"]
        .into_iter()
        .enumerate()
        .map(|(i, title)| {
            crate::api::parse_track(
                &serde_json::json!({"id":i,"title":title,"artists":[{"name":"Артист"}]}),
            )
            .unwrap()
        })
        .collect();
    let mut rows = Rows {
        tracks,
        ..Default::default()
    };
    rows.filter("СеВеР");
    assert_eq!(rows.index(1), Some(2));
    let index = rows.search.as_ptr();
    rows.filter("АРТИСТ");
    assert_eq!(rows.index(1), Some(1));
    assert_eq!(index, rows.search.as_ptr());
    rows.filter("never");
    assert_eq!(rows.index(0), None);
    rows.filter("");
    assert_eq!(rows.index(2), Some(2));
}

#[test]
fn editing_the_query_matches_fresh_search_and_prefers_contiguous_names() {
    let records = [
        ("Строка 101", "Радар", "", "Набор 003"),
        ("Строка 102", "Лето", "", "Набор 101"),
        ("Перевёрнутый мир", "Радар", "Acoustic", "Небо"),
        ("Небо", "Лето", "", "Утро"),
    ];
    let tracks: TrackSequence = records
        .iter()
        .enumerate()
        .map(|(id, &(title, artist, version, album))| {
            let mut t = crate::api::parse_track(
                &serde_json::json!({"id":id,"title":title,"artists":[{"name":artist}]}),
            )
            .unwrap();
            t.version = version.into();
            t.album_title = album.into();
            t
        })
        .collect();
    let new = || Rows {
        tracks: tracks.clone(),
        ..Default::default()
    };
    let mut current = new();
    for (query, expect) in [
        ("РАДАР", vec![0, 2]),
        ("Радар — перевер", vec![2]),
        ("радАр   мир  acoustic", vec![2]),
        ("мир – РАДАР", vec![2]),
        ("Набор 101", vec![1]),
        ("Набор 10", vec![1]),
        ("Набор 101 Радар", vec![0]),
        ("Небо", vec![2, 3]),
        ("НЕБО РАДАР", vec![2]),
        ("нёбо Nonexistent", vec![]),
        ("   ", vec![0, 1, 2, 3]),
    ] {
        for i in query
            .char_indices()
            .map(|(i, _)| i)
            .skip(1)
            .chain([query.len()])
        {
            let mut fresh = new();
            current.filter(&query[..i]);
            fresh.filter(&query[..i]);
            assert_eq!(current.view, fresh.view, "{}", &query[..i]);
        }
        let result = (0..records.len())
            .filter_map(|i| current.index(i))
            .collect::<Vec<_>>();
        assert_eq!(result, expect, "{query}");
    }
}
