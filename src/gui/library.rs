use super::*;
use crate::stream::Load;
use serde_json::{json, Value};

const PAGE: usize = 50;

enum Action {
    Wave(Vec<String>),
    Clip(String),
    Genre(String),
    Artist(String, bool),
    Import(Option<Arc<Track>>),
}

struct Row {
    label: String,
    selected: bool,
    action: Action,
}

impl Row {
    fn new(label: String, action: Action) -> Self {
        Self {
            label,
            action,
            selected: false,
        }
    }
    fn text(&self) -> SharedString {
        match &self.action {
            Action::Artist(..) | Action::Import(Some(_)) => {
                format!("{}  {}", if self.selected { "✓" } else { "○" }, self.label).into()
            }
            _ => self.label.as_str().into(),
        }
    }
}

#[derive(Default)]
pub(super) struct State {
    rows: Vec<Row>,
    page: usize,
    token: Arc<Load>,
    reading: bool,
    query: String,
    genre: String,
}

impl Drop for State {
    fn drop(&mut self) {
        self.token.cancel();
    }
}

fn id(v: &Value) -> Option<String> {
    v.as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| v.as_u64().map(|n| n.to_string()))
}

fn wave(v: &Value) -> Option<Row> {
    let mut seeds: Vec<String> = v["seeds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s.as_str())
        .filter(|s| s.contains(':') && s.len() <= 2048)
        .map(str::to_owned)
        .collect();
    if seeds.is_empty() {
        let s = if let Some(s) = v["stationId"].as_str().filter(|s| s.contains(':')) {
            s.into()
        } else {
            format!("{}:{}", id(&v["id"]["type"])?, id(&v["id"]["tag"])?)
        };
        seeds.push(s);
    }
    let name = v["title"].as_str().unwrap_or("Моя волна");
    let desc = v["subTitle"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|s| format!(" · {s}"))
        .unwrap_or_default();
    Some(Row::new(format!("{name}{desc}"), Action::Wave(seeds)))
}

fn clip(v: &Value) -> Option<Row> {
    let clip = id(&v["clipId"]).or_else(|| id(&v["id"]))?;
    if !clip.bytes().all(|b| b.is_ascii_digit())
        || v["isAvailable"] == false
        || v["available"] == false
    {
        return None;
    }
    let artists = v["artists"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["name"].as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let title = v["title"].as_str()?;
    Some(Row::new(
        if artists.is_empty() {
            title.into()
        } else {
            format!("{artists} — {title}")
        },
        Action::Clip(clip),
    ))
}

fn search_items(v: &Value) -> impl Iterator<Item = &Value> {
    ["bestResults", "results", "items", "clips", "waves"]
        .into_iter()
        .filter_map(|k| v[k].as_array())
        .flatten()
        .map(|x| x.get("data").unwrap_or(x))
}

fn search_rows(v: &Value, clips: bool) -> Vec<Row> {
    let mut rows = Vec::new();
    for item in search_items(v) {
        let row = if clips {
            clip(item.get("clip").unwrap_or(item))
        } else {
            wave(item.get("wave").unwrap_or(item))
        };
        if let Some(row) = row {
            if !rows
                .iter()
                .any(|old: &Row| match (&old.action, &row.action) {
                    (Action::Wave(a), Action::Wave(b)) => a == b,
                    (Action::Clip(a), Action::Clip(b)) => a == b,
                    _ => false,
                })
            {
                rows.push(row);
            }
        }
    }
    rows
}

fn norm(text: &str) -> String {
    text.to_lowercase()
        .replace('ё', "е")
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

fn matches_track(t: &Track, line: &str) -> bool {
    let mut title = norm(&t.title);
    let version = norm(&t.version);
    if !title.ends_with(&version) {
        title.push_str(&version);
    }
    let artist = norm(&t.artists);
    if title.is_empty() || artist.is_empty() {
        return false;
    }
    for separator in [" — ", " – ", " - ", "\t"] {
        if line.match_indices(separator).any(|(i, _)| {
            let (left, right) = line.split_at(i);
            let a = norm(left);
            let b = norm(&right[separator.len()..]);
            (a == artist && b == title) || (a == title && b == artist)
        }) {
            return true;
        }
    }
    false
}

async fn match_import(api: &Api, line: &str) -> Result<Option<Arc<Track>>, String> {
    Ok(api
        .search_data(line, "track")
        .await?
        .tracks
        .into_iter()
        .find(|t| matches_track(t, line))
        .map(Arc::new))
}

fn import_rows(api: &Api, query: &str, load: &Load) -> Result<Vec<Row>, String> {
    let lines: Vec<_> = query
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(201)
        .collect();
    if lines.len() > 200 || lines.iter().any(|s| s.chars().nth(250).is_some()) {
        return Err("До 200 строк по 250 символов".into());
    }
    let mut matched = HashMap::with_capacity(lines.len());
    let mut pending = Vec::new();
    for &line in &lines {
        if let std::collections::hash_map::Entry::Vacant(slot) = matched.entry(line) {
            slot.insert(None);
            pending.push(line);
        }
    }
    for pair in pending.chunks(2) {
        let first = match_import(api, pair[0]);
        if let [a, b] = pair {
            let (left, right) =
                load.wait(futures_lite::future::try_zip(first, match_import(api, b)))?;
            matched.insert(*a, left);
            matched.insert(*b, right);
        } else {
            matched.insert(pair[0], load.wait(first)?);
        }
    }
    Ok(lines
        .into_iter()
        .map(|line| {
            let track = matched[line].clone();
            let label = if let Some(t) = &track {
                format!("{} — {}", t.artists, t.title)
            } else {
                format!("Не найдено · {line}")
            };
            Row {
                label,
                selected: track.is_some(),
                action: Action::Import(track),
            }
        })
        .collect())
}

fn fetch(net: &Net, tab: i32, query: &str, genre: &str, load: &Load) -> Result<Vec<Row>, String> {
    let api = &net.api;
    match tab {
        1 if query.is_empty() => {
            let mut rows = Vec::new();
            let mut seen = std::collections::HashSet::new();
            let mut page = 0u64;
            let mut previous = Vec::new();
            loop {
                if load.cancelled() {
                    return Err("Отменено".into());
                }
                let v = api.landing_data(
                    &format!("/users/{}/likes/clips?page={page}&page-size=100", net.uid),
                    load,
                )?;
                let mut ids = Vec::new();
                let before = rows.len();
                for item in search_items(&v) {
                    let entry = item.get("clip").unwrap_or(item);
                    if let Some(row) = clip(entry) {
                        if let Action::Clip(key) = &row.action {
                            ids.push((key.clone(), true));
                            if seen.insert(key.clone()) {
                                rows.push(row);
                            }
                        }
                    } else if let Some(key) = id(&entry["clipId"]).or_else(|| id(&entry["id"])) {
                        ids.push((key, false));
                    }
                }
                if ids.is_empty() || (before == rows.len() && ids == previous) {
                    break;
                }
                previous = ids;
                page += 1;
                let per = v["pager"]["perPage"].as_u64().unwrap_or(100);
                if per == 0 || v["pager"]["total"].as_u64().unwrap_or(0) <= page.saturating_mul(per)
                {
                    break;
                }
            }
            Ok(rows)
        }
        1 => api
            .mixed_search(query, "clip", load)
            .map(|v| search_rows(&v, true)),
        2 => {
            let response = api
                .mixed_search(query, "wave", load)
                .map(|v| search_rows(&v, false));
            if response.as_ref().is_ok_and(|rows| !rows.is_empty()) || load.cancelled() {
                return response;
            }
            let alternatives = load
                .wait(api.search_data(query, "track"))?
                .tracks
                .into_iter()
                .take(8)
                .map(|track| {
                    Row::new(
                        format!("Волна по треку · {} — {}", track.artists, track.title),
                        Action::Wave(vec![format!("track:{}", track.id)]),
                    )
                })
                .collect::<Vec<_>>();
            if alternatives.is_empty() {
                response
            } else {
                Ok(alternatives)
            }
        }
        3 => {
            let v = api.landing_data("/feed/wizard2-new/get-genres", load)?;
            Ok(v["genres"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|g| {
                    Some(Row::new(
                        g["title"].as_str()?.into(),
                        Action::Genre(id(&g["id"])?),
                    ))
                })
                .collect())
        }
        5 => {
            let v=api.post_raw("/feed/wizard2-new/get-artists-by-genre",&json!({"genre":genre,"showedArtists":[],"likedArtists":[],"unlikedArtists":[],"countOfNewArtists":40}),load)?;
            let likes: std::collections::HashSet<_> = v["likedArtists"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(id)
                .collect();
            Ok(v["artists"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| {
                    let key = id(&a["id"])?;
                    let liked = likes.contains(&key);
                    Some(Row {
                        label: a["name"].as_str()?.into(),
                        action: Action::Artist(key, liked),
                        selected: liked,
                    })
                })
                .collect())
        }
        4 => import_rows(api, query, load),
        _ => Err("Недоступно".into()),
    }
}

pub(super) fn bind(app: &App<'_>) {
    app.on_library(|tab| with_ctx(|c| c.library_open(tab)));
    app.on_clip_like(|i| with_ctx(|c| c.clip_like(i)));
    app.on_library_pick(|i, secondary| with_ctx(|c| c.library_pick(i, secondary)));
    app.on_library_action(|action| with_ctx(|c| c.library_action(&action)));
}

impl Ctx {
    pub(super) fn library_open(self: &Rc<Self>, tab: i32) {
        if tab == 0 {
            self.library_open(-1);
            let ui = self.ui();
            let app = ui.global::<App>();
            app.set_menu_open(false);
            app.set_account_open(false);
            app.set_eq_open(false);
            app.set_fullscreen(false);
            self.navigate(Page::Downloads, None, !app.get_logged_out());
            return;
        }
        let ui = self.ui();
        let app = ui.global::<App>();
        if tab > 0 && app.get_logged_out() {
            return;
        }
        {
            let mut st = self.st.borrow_mut();
            let lib = &mut st.library;
            lib.token.cancel();
            lib.reading = false;
            lib.query = String::new();
            lib.rows = Vec::new();
            lib.page = 0;
        }
        app.set_library_open(tab >= 0);
        app.set_library_tab(tab);
        app.set_clip_collection(false);
        app.set_library_busy(false);
        let from_search = matches!(tab, 1 | 2)
            && app.get_page() == Page::Search
            && !app.get_search_text().trim().is_empty();
        app.set_library_query(if from_search {
            app.get_search_text()
        } else {
            SharedString::new()
        });
        app.set_library_message(SharedString::new());
        app.set_library_next(false);
        app.set_library_prev(false);
        app.set_library_rows(ModelRc::default());
        if tab < 0 {
            return;
        }
        app.set_menu_open(false);
        app.set_account_open(false);
        app.set_eq_open(false);
        if from_search || matches!(tab, 1 | 3 | 5) {
            self.library_action("search")
        }
    }

    fn library_render(&self) {
        let st = self.st.borrow();
        let lib = &st.library;
        let ui = self.ui();
        let app = ui.global::<App>();
        let entries = lib
            .rows
            .iter()
            .skip(lib.page * PAGE)
            .take(PAGE)
            .map(Row::text)
            .collect::<Vec<_>>();
        app.set_library_rows(ModelRc::from(Rc::new(VecModel::from(entries))));
        app.set_library_prev(lib.page > 0);
        app.set_library_next((lib.page + 1) * PAGE < lib.rows.len());
        Self::library_status(&app, lib);
    }

    fn library_status(app: &App<'_>, lib: &State) {
        let message = if lib.rows.is_empty() {
            match app.get_library_tab() {
                1 => "Клипов не найдено",
                2 => "Яндекс не предложил волну. Измените описание",
                _ => "Нет результатов",
            }
            .into()
        } else {
            let count = lib.rows.len();
            match app.get_library_tab() {
                1 => format!("Клипы откроются в Яндекс Музыке · {count}"),
                4 | 5 => format!(
                    "Выбрано {} из {count}",
                    lib.rows.iter().filter(|r| r.selected).count()
                ),
                _ => format!(
                    "{}–{} из {count}",
                    lib.page * PAGE + 1,
                    ((lib.page + 1) * PAGE).min(count)
                ),
            }
        };
        app.set_library_message(message.into());
    }

    fn library_action(self: &Rc<Self>, action: &str) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let tab = app.get_library_tab();
        if !app.get_library_open() {
            return;
        }
        if app.get_library_busy() {
            let st = self.st.borrow();
            if action != "search"
                || !st.library.reading
                || st.library.query == app.get_library_query().trim()
            {
                return;
            }
        }
        match action {
            "next" | "prev" => {
                let mut st = self.st.borrow_mut();
                let lib = &mut st.library;
                if action == "next" && (lib.page + 1) * PAGE < lib.rows.len() {
                    lib.page += 1;
                }
                if action == "prev" {
                    lib.page = lib.page.saturating_sub(1);
                }
                drop(st);
                self.library_render();
                return;
            }
            "apply" | "import" => {
                self.library_save(tab);
                return;
            }
            "search" => {}
            _ => return,
        }
        let query = app.get_library_query().trim().to_owned();
        if (tab == 2 || tab == 4) && query.is_empty() {
            app.set_library_message("Введите запрос".into());
            return;
        }
        if tab != 4 && query.chars().count() > 350 {
            app.set_library_message("Сократите запрос".into());
            return;
        }
        let token = Arc::new(Load::default());
        let (net, genre) = {
            let mut st = self.st.borrow_mut();
            st.library.token.cancel();
            st.library.token = token.clone();
            st.library.reading = true;
            st.library.page = 0;
            st.library.query = query.clone();
            st.library.rows.clear();
            (st.net.clone(), st.library.genre.clone())
        };
        app.set_clip_collection(tab == 1 && query.is_empty());
        app.set_library_message("Загрузка…".into());
        app.set_library_rows(ModelRc::default());
        app.set_library_next(false);
        app.set_library_prev(false);
        app.set_library_busy(true);
        let work = move || {
            let result = if let Some(net) = &net {
                fetch(net, tab, &query, &genre, &token)
            } else {
                Err("Войдите в аккаунт".into())
            };
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| {
                    if token.cancelled() {
                        return;
                    }
                    let ui = c.ui();
                    let app = ui.global::<App>();
                    c.st.borrow_mut().library.reading = false;
                    app.set_library_busy(false);
                    if !net.as_ref().is_some_and(|n| c.current_session(n)) {
                        c.library_open(-1);
                        return;
                    }
                    match result {
                        Ok(rows) => {
                            c.st.borrow_mut().library.rows = rows;
                            c.library_render();
                        }
                        Err(e) => app.set_library_message(e.into()),
                    }
                })
            });
        };
        if tab == 4 {
            crate::net::background(work)
        } else {
            crate::net::interactive(work)
        }
    }

    fn clip_like(self: &Rc<Self>, i: i32) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if !app.get_library_open()
            || app.get_library_tab() != 1
            || app.get_library_busy()
            || !(0..PAGE as i32).contains(&i)
        {
            return;
        }
        let (net, token, id, index, add) = {
            let st = self.st.borrow();
            let Some(net) = st.net.clone() else { return };
            let lib = &st.library;
            let index = lib.page * PAGE + i as usize;
            let Some(Row {
                action: Action::Clip(id),
                ..
            }) = lib.rows.get(index)
            else {
                return;
            };
            (
                net,
                lib.token.clone(),
                id.clone(),
                index,
                !lib.query.is_empty(),
            )
        };
        app.set_library_busy(true);
        crate::net::interactive(move || {
            let result = net.api.clip_like(&net.uid, &id, add);
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| {
                    if token.cancelled() || !c.current_session(&net) {
                        return;
                    }
                    let ui = c.ui();
                    let app = ui.global::<App>();
                    app.set_library_busy(false);
                    match result {
                        Ok(()) if add => app.set_library_message("Клип в коллекции".into()),
                        Ok(()) => {
                            let mut st = c.st.borrow_mut();
                            let lib = &mut st.library;
                            lib.rows.remove(index);
                            lib.page = lib.page.min(lib.rows.len().saturating_sub(1) / PAGE);
                            drop(st);
                            c.library_render();
                        }
                        Err(e) => app.set_library_message(e.into()),
                    }
                })
            });
        });
    }

    fn library_pick(self: &Rc<Self>, i: i32, secondary: bool) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if i < 0 || i as usize >= PAGE || app.get_library_busy() || !app.get_library_open() {
            return;
        }
        let mut st = self.st.borrow_mut();
        let lib = &mut st.library;
        let index = lib.page * PAGE + i as usize;
        let Some(row) = lib.rows.get_mut(index) else {
            return;
        };
        match &row.action {
            Action::Wave(seeds) => {
                let source = Source::Wheel {
                    seeds: seeds.clone(),
                    title: row.label.clone(),
                };
                drop(st);
                self.library_open(-1);
                self.navigate(Page::Wave, None, true);
                self.player.send(Cmd::Wave(source));
                self.start();
            }
            Action::Clip(id) => {
                let url = format!("https://music.yandex.ru/video?ids={id}");
                drop(st);
                if secondary {
                    sys::copy_text(&url);
                    self.toast("Ссылка скопирована")
                } else {
                    sys::open_url(&url)
                }
            }
            Action::Genre(genre) => {
                lib.genre = genre.clone();
                drop(st);
                self.library_open(5);
            }
            Action::Artist(..) | Action::Import(Some(_)) => {
                row.selected = !row.selected;
                let label = row.text();
                drop(st);
                app.get_library_rows().set_row_data(i as usize, label);
                Self::library_status(&app, &self.st.borrow().library);
            }
            _ => {}
        }
    }

    fn library_save(self: &Rc<Self>, tab: i32) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let st = self.st.borrow();
        let Some(net) = st.net.clone() else { return };
        let lib = &st.library;
        if lib.query != app.get_library_query().trim() {
            app.set_library_message("Сначала обновите результаты".into());
            return;
        }
        let genre = lib.genre.clone();
        let token = lib.token.clone();
        let mut tracks = Vec::new();
        let (mut likes, mut removed) = (Vec::new(), Vec::new());
        for row in &lib.rows {
            match &row.action {
                Action::Import(Some(t)) if row.selected => tracks.push(t.as_ref().clone()),
                Action::Artist(id, was) if row.selected != *was => {
                    if row.selected {
                        likes.push(id.clone())
                    } else {
                        removed.push(id.clone())
                    }
                }
                _ => {}
            }
        }
        if tracks.is_empty() && likes.is_empty() && removed.is_empty() {
            app.set_library_message("Нет выбранных изменений".into());
            return;
        }
        drop(st);
        app.set_library_busy(true);
        app.set_library_message("Сохраняем…".into());
        crate::net::background(move || {
            let result = if tab == 5 {
                net.api
                    .save_preferences(&genre, &likes, &removed)
                    .map(|()| "Предпочтения сохранены".to_owned())
            } else {
                let title = format!("Импорт · {}", chrono::Local::now().format("%d.%m.%Y %H:%M"));
                net.api.create_playlist(&net.uid, &title).and_then(|p| {
                    let res = net.api.add_to_playlist(&net.uid, &p.kind, &tracks);
                    Self::refresh_playlist(&net, &net.uid, &p.kind);
                    res.map_err(|_| {
                        format!("Создан «{title}». Проверьте его содержимое в коллекции")
                    })?;
                    Ok(format!("«{title}» · добавлено {}", tracks.len()))
                })
            };
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| {
                    if !c.current_session(&net) {
                        return;
                    }
                    let ok = result.is_ok();
                    if !token.cancelled() {
                        c.ui().global::<App>().set_library_busy(false);
                        if ok {
                            c.library_open(-1);
                        }
                    }
                    c.toast(result.unwrap_or_else(|e| e));
                })
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_clips_waves_and_unavailable_entries() {
        let v = json!({"bestResults":[{"data":{"clip":{"clipId":"64","title":"A"}}}],
        "results":[{"clipId":64,"title":"A"},{"clip":{"id":"4&foo","title":"B"}},{"clipId":56,"available":false,"title":"C"},{"wave":{"title":"W","seeds":["genre:rock"]}},{"id":{"type":"genre","tag":"pop"}}]});
        let clips = search_rows(&v, true);
        assert_eq!(clips.len(), 1);
        assert!(matches!(&clips[0].action,Action::Clip(id) if id=="64"));
        let rows = search_rows(&v, false);
        assert_eq!(rows.len(), 2);
        assert!(matches!(&rows[1].action,Action::Wave(seeds) if seeds==&["genre:pop"]));
    }

    #[test]
    fn import_keeps_order_and_duplicates_while_resolving_distinct_lines_in_pairs() {
        let server = crate::test_server::Server::new();
        let api = server.api();
        let load = Load::default();
        std::thread::scope(|scope| {
            let query = "Band - Set — Song1\nBand — Song2\n Band - Set — Song1 \nBand - Song3";
            let work = scope.spawn(|| import_rows(&api, query, &load));
            let first = server.request();
            let second = server.request();
            server.assert_idle();
            for req in [second, first] {
                assert!(req.path.starts_with("/search?"));
                let (id, title) = if req.path.contains("Song1") {
                    (1, "Set — Song1")
                } else {
                    assert!(req.path.contains("Song2"));
                    (2, "Song2")
                };
                let track = json!({"id":id,"title":title,"artists":[{"id":1,"name":"Band"}]});
                req.respond(
                    200,
                    &json!({"result":{"tracks":{"results":[track]}}}).to_string(),
                );
            }
            let last = server.request();
            assert!(last.path.contains("Song3"));
            last.respond(200, r#"{"result":{"tracks":{"results":[]}}}"#);
            let rows = work.join().unwrap().unwrap();
            assert_eq!(rows.len(), 4);
            let ids = rows
                .iter()
                .map(|r| match &r.action {
                    Action::Import(Some(t)) if r.selected => t.id.as_str(),
                    Action::Import(None) if !r.selected => "",
                    _ => panic!("unexpected import row"),
                })
                .collect::<Vec<_>>();
            assert_eq!(ids, ["1", "2", "1", ""]);
        });
        server.assert_idle();
    }

    #[test]
    fn cancelled_import_drops_both_requests_and_does_not_start_the_next_pair() {
        let server = crate::test_server::Server::new();
        let api = server.api();
        let load = Load::default();
        std::thread::scope(|scope| {
            let work = scope.spawn(|| import_rows(&api, "A - B\nC - D\nE - F\nG - H", &load));
            let first = server.request();
            let second = server.request();
            load.cancel();
            assert!(work.join().unwrap().is_err());
            first.expect_closed();
            second.expect_closed();
        });
        server.assert_idle();
    }

    #[test]
    fn repeated_clip_pages_finish_without_losing_available_items_or_duplicating_rows() {
        let server = crate::test_server::Server::new();
        let net = Net::new(server.api(), "42".into(), Arc::new(|| {}));
        let load = Load::default();
        std::thread::scope(|scope| {
            let work = scope.spawn(|| fetch(&net, 1, "", "", &load));
            for (page, id, available) in [(0, 1, false), (1, 2, true), (2, 2, true)] {
                let req = server.request();
                assert!(req
                    .path
                    .starts_with(&format!("/users/42/likes/clips?page={page}&")));
                let v = json!({"clips":[{"clipId":id,"title":"Test","available":available}],"pager":{"total":1234,"perPage":1}});
                req.respond(200, &v.to_string());
            }
            let rows = work.join().unwrap().unwrap();
            assert_eq!(rows.len(), 1);
            assert!(matches!(&rows[0].action,Action::Clip(id) if id=="2"));
        });
        server.assert_idle();
    }

    #[test]
    fn unavailable_clip_page_repeated_under_an_unbounded_total_ends_the_load() {
        let server = crate::test_server::Server::new();
        let net = Net::new(server.api(), "42".into(), Arc::new(|| {}));
        let load = Load::default();
        std::thread::scope(|scope| {
            let work = scope.spawn(|| fetch(&net, 1, "", "", &load));
            for page in 0..2 {
                let req = server.request();
                assert!(req.path.contains(&format!("page={page}&")));
                let v = json!({"items":[{"clip":{"id":"3","available":false}}],"pager":{"total":u64::MAX,"perPage":1}});
                req.respond(200, &v.to_string());
            }
            assert!(work.join().unwrap().unwrap().is_empty());
        });
        server.assert_idle();
    }

    #[test]
    fn import_requires_exact_artist_title_and_version() {
        let mut t = crate::api::parse_track(
            &json!({"id":2,"title":"Мёд","artists":[{"name":"Группа","id":3}]}),
        )
        .unwrap();
        assert!(matches_track(&t, "группа - МЕД"));
        assert!(!matches_track(&t, "Другой — Мёд"));
        assert!(!matches_track(&t, "Груп — паМёд"));
        t.version = "Live".into();
        assert!(!matches_track(&t, "Группа — Мёд"));
        assert!(matches_track(&t, "Группа — Мёд (Live)"));
    }

    #[test]
    fn missing_playlist_visibility_is_not_public_or_private() {
        for (visibility, expected) in [("private", Some(false)), ("public", Some(true)), ("", None)]
        {
            let v = json!({"uid":1,"kind":2,"visibility":visibility});
            assert_eq!(crate::api::parse_playlist(&v).unwrap().public, expected);
        }
    }
}
