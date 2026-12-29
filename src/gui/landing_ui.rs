//! «Для вас и Тренды», «Концерты», «Книги и подкасты» и чарт: блоки из скелета
//! складываются в одну модель, каждый блок заполняется, когда приходят его данные.

use super::*;
use crate::landing::{BlockDef, LBlock as Block, LCard as Card2};
use crate::net::group_digits;
use crate::images::ImageWindow;

#[derive(Default)]
struct LandingState {
    page: Option<Page>,
    skeleton: Option<Arc<Data>>,
    tab: HashMap<String, usize>,
    defs: Vec<BlockDef>,
    shown: Vec<Option<Arc<Data>>>,
    /// Карточки и треки, которые сейчас на экране, — по ним открываются клики.
    cards: Vec<CardSelection>,
    windows: Vec<Rc<ImageWindow>>,
    revision: i32,
    /// Выбранная вкладка внутри блока («топ / по жанру»), по id блока.
    sub: HashMap<String, usize>,
    model: Option<Rc<VecModel<LBlock>>>,
    chart_shown: Option<Arc<Data>>,
    chart_window: Rc<ImageWindow>,
    concert_cities: Vec<String>,
    concert_city: String,
    concert_query: String,
}

thread_local! {
    static LS: RefCell<LandingState> = RefCell::new(LandingState::default());
}

#[derive(Clone, Default)]
struct CardSelection {
    tab: usize,
    indices: Vec<usize>,
}

impl CardSelection {
    fn source<'a>(&self, block: &'a Block) -> &'a [Card2] {
        block.tabs.get(self.tab).map_or(&block.cards, |entry| &entry.2)
    }
}

impl LandingState {
    fn card(&self, block: usize, index: usize) -> Option<&Card2> {
        let Data::Block(data) = self.shown.get(block)?.as_deref()? else { return None };
        let selection = self.cards.get(block)?;
        selection.source(data).get(*selection.indices.get(index)?)
    }

    fn tracks(&self, block: Option<usize>) -> Option<&Arc<[Track]>> {
        let data = match block {
            Some(i) => self.shown.get(i).and_then(Option::as_deref),
            None => self.chart_shown.as_deref(),
        };
        match data {
            Some(Data::Block(data)) => Some(&data.tracks),
            _ => None,
        }
    }
}

impl Ctx {
    fn chart_model(&self, b: &Block) -> ModelRc<ChartRow> {
        let items: Vec<_> = b.tracks.iter().zip(&b.chart).map(|(track, (pos, trend))| ChartRow {
            item: self.track_item(track), pos: pos.to_string().into(), trend: *trend,
        }).collect();
        ModelRc::from(Rc::new(VecModel::from(items)))
    }

    pub(super) fn set_artwork_range<T: Clone + 'static, const N: usize>(
        &self,
        view: &Rc<ImageWindow>,
        rows: ModelRc<T>,
        range: (i32, i32),
        source: impl Fn(usize) -> [Option<(String, u32)>; N],
        images: fn(&mut T) -> [&mut Image; N],
    ) {
        let Some((old, new)) = view.update(range.0, range.1, rows.row_count()) else { return };
        if !old.is_empty() {
            self.images.prune();
            for index in old.clone().filter(|i| !new.contains(i)) {
                if let Some(mut item) = rows.row_data(index) {
                    let mut changed = false;
                    for image in images(&mut item) {
                        if image.size().width > 0 {
                            *image = Image::default();
                            changed = true;
                        }
                    }
                    if changed { rows.set_row_data(index, item); }
                }
            }
        }
        for index in new.filter(|i| !old.contains(i)) {
            for (slot, job) in source(index).into_iter().enumerate() {
                let Some((url, px)) = job else { continue };
                let model = rows.clone();
                self.images.visible(view, index, &url, px, move |img| {
                    if let Some(mut item) = model.row_data(index) {
                        *images(&mut item)[slot] = img.clone();
                        model.set_row_data(index, item);
                    }
                });
            }
        }
    }

    fn visible_landing(&self, block: usize, revision: i32, first: i32, last: i32) {
        let Some((view, row)) = LS.with(|l| {
            let l = l.borrow();
            let row = l.model.as_ref()?.row_data(block)?;
            if row.revision != revision || !row.ready { return None; }
            Some((l.windows.get(block)?.clone(), row))
        }) else { return };
        if matches!(row.kind.as_str(), "CHART_TRACKS" | "SMART_OPEN_PLAYLIST" | "OPEN_PLAYLIST" | "NON_MUSIC_OPEN_PLAYLIST") {
            let px = self.size_for(40.0);
            let source = |i| [track_artwork(Some(block), i, px)];
            if row.kind == "CHART_TRACKS" {
                self.set_artwork_range(&view, row.chart, (first, last), source, |c| [&mut c.item.cover]);
            } else {
                self.set_artwork_range(&view, row.tracks, (first, last), source, |t| [&mut t.cover]);
            }
            return;
        }
        let kind = row.kind.as_str();
        let concert = kind.starts_with("CONCERTS") || kind == "VIEWED_CONCERTS";
        let release = matches!(kind, "NEW_RELEASES" | "EDITORIAL_NEW_RELEASES");
        let sizes = match kind {
            "LIKES_AND_HISTORY" => [58.0, 48.0, 48.0],
            "ALBUM_PROMO" => [80.0, 321.0, 0.0],
            "SIMPLE_ALBUM_PROMO" => [64.0, 0.0, 0.0],
            "NEW_RELEASES" | "EDITORIAL_NEW_RELEASES" => [64.0, 282.0, 0.0],
            "SETS_BY_WAVES" | "WAVES" => [321.0, 0.0, 0.0],
            "CONCERTS_BIG" => [333.0, 0.0, 0.0],
            "CONCERTS_PERSONAL" | "CONCERTS_TOP" | "VIEWED_CONCERTS" | "CONCERTS_GRID" => [265.0, 0.0, 0.0],
            "DONATIONS" => [156.0, 0.0, 0.0],
            "MIXES_MUSIC" | "MIXES_GRID" => [115.0, 99.0, 0.0],
            "EDITORIAL_PROMOTIONS" => [356.0, 0.0, 0.0],
            "CONTINUE_LISTEN" => [58.0, 0.0, 0.0],
            "IN_STYLE" => [186.0, 0.0, 0.0],
            _ => [191.0, 0.0, 0.0],
        }.map(|css| if css > 0.0 { self.size_for(css) } else { 0 });
        let source = |i: usize| LS.with(|l| {
            let l = l.borrow();
            let Some(card) = l.card(block, i) else { return Default::default() };
            std::array::from_fn(|slot| {
                let px = sizes[slot];
                if px == 0 { return None; }
                let index = if release && slot < 2 { 1 - slot } else { slot };
                let uri = card.covers.get(index).filter(|s| !s.is_empty())?;
                Some((crate::api::pic(uri, if concert { afisha_size(px) } else { px }), px))
            })
        });
        self.set_artwork_range(&view, row.cards, (first, last), source, |c| [&mut c.cover, &mut c.cover2, &mut c.cover3]);
    }

    fn visible_chart(&self, first: i32, last: i32) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if app.get_page() != Page::Chart { return; }
        let view = LS.with(|l| l.borrow().chart_window.clone());
        let px = self.size_for(40.0);
        self.set_artwork_range(&view, app.get_chart_rows(), (first, last),
            |i| [track_artwork(None, i, px)], |c| [&mut c.item.cover]);
    }

    fn release_block_images(&self, block: &LBlock) {
        self.images.release_models(&[
            block.cards.as_any(), block.tabs.as_any(), block.tracks.as_any(), block.chart.as_any(),
        ]);
    }

    fn release_feed_images(&self) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let blocks: Vec<_> = app.get_landing_blocks().iter().collect();
        let tabs = app.get_landing_tabs();
        let mut removed = vec![tabs.as_any()];
        for b in &blocks {
            removed.extend([b.cards.as_any(), b.tabs.as_any(), b.tracks.as_any(), b.chart.as_any()]);
        }
        self.images.release_models(&removed);
    }
}

fn track_artwork(block: Option<usize>, index: usize, px: u32) -> Option<(String, u32)> {
    LS.with(|l| {
        let l = l.borrow();
        let uri = l
            .tracks(block)?
            .get(index)?
            .cover
            .as_deref()
            .filter(|s| !s.is_empty())?;
        Some((crate::api::pic(uri, px), px))
    })
}

pub(super) const CHART: &str = "lblock:CHART_TRACKS|/landing3/chart";
const FEED: &str = "/concerts/feed";
/// Жёлтое пятно под датой концерта (ConcertImage_dateBackground).
const DATE_BG: &str = "avatars.mds.yandex.net/get-music-misc/28052/img.69aab8c335547735b2df1c54/%%";

fn color(c: Option<[u8; 3]>) -> Color {
    c.map(rgb).unwrap_or(Color::from_argb_u8(0, 0, 0, 0))
}

/// Карточные блоки, которые рисуются одной лентой.
fn view_kind(kind: &str) -> &str {
    match kind {
        "RECOMMENDED_PLAYLISTS" | "NEW_PLAYLISTS" | "EDITORIAL_COMPILATION" | "NON_MUSIC_EDITORIAL_COMPILATION" | "PERSONAL_PLAYLISTS"
        | "EDITORIAL_ARTISTS" | "PERSONAL_ARTISTS" | "EDITORIAL_ALBUMS" | "NON_MUSIC_CATALOG" => "CARDS",
        "ARTIST_RECOMMENDATIONS_PROMO" => "ALBUM_PROMO",
        "SIMPLE_ARTIST_RECOMMENDATIONS_PROMO" => "SIMPLE_ALBUM_PROMO",
        k => k,
    }
}

fn is_empty(b: &Block) -> bool {
    b.cards.is_empty() && b.tracks.is_empty() && b.banner.is_none() && b.tabs.iter().all(|t| t.2.is_empty())
}

/// Скрытые блоки для строки в настройках. Пусто — строка не показывается.
pub(super) fn hidden_titles(cfg: &crate::config::Config) -> String {
    cfg.hidden_blocks.iter().map(|h| h.title.as_str()).collect::<Vec<_>>().join(", ")
}

/// У afisha другие размеры картинок: только 100, 200 и 400.
fn afisha_size(px: u32) -> u32 {
    [100, 200, 400].into_iter().find(|&s| s >= px).unwrap_or(400)
}

fn city_options(cities: &[String], query: &str) -> ModelRc<SharedString> {
    let query = query.trim().to_lowercase();
    let matching: Vec<SharedString> = cities.iter()
        .filter(|city| city.to_lowercase().contains(&query))
        .map(|city| city.as_str().into())
        .collect();
    ModelRc::from(Rc::new(VecModel::from(matching)))
}

impl Ctx {
    fn selector_key(def: &BlockDef) -> String {
        format!("{}:{}:{}:{}", def.kind, def.id.len(), def.id, def.uri.as_deref().unwrap_or_default())
    }

    fn landing_key(def: &BlockDef) -> Option<String> {
        let kind = if def.kind == "CONCERTS_GRID" { "CONCERTS_BIG" } else { &def.kind };
        def.uri.as_ref().map(|u| format!("lblock:{kind}|{u}"))
    }

    /// Блоки текущей вкладки: «шапка» скелета, полоса вкладок, блоки вкладки.
    fn landing_defs(&self, page: Page, sk: Option<&crate::landing::Skeleton>, selected: usize) -> Vec<BlockDef> {
        let def = |kind: &str, title: &str, uri: Option<&str>| BlockDef {
            id: kind.to_string(),
            kind: kind.to_string(),
            title: title.to_string(),
            desc: String::new(),
            uri: uri.map(String::from),
            more: false,
        };
        if page == Page::Concerts {
            return vec![def("CONCERTS_BIG", "Топ для вас", Some(FEED)), def("CONCERTS_GRID", "Концерты для вас", Some(FEED))];
        }
        let Some(sk) = sk else { return Vec::new() };
        let st = self.st.borrow();
        let shown = |d: &&BlockDef| !matches!(d.kind.as_str(), "CONCERTS_PERSONAL" | "CONCERTS_TOP" | "VIEWED_CONCERTS")
            && !st.cfg.hidden_blocks.iter().any(|h| h.id == d.id);
        let mut out: Vec<BlockDef> = sk.head.iter().filter(shown).cloned().collect();
        if !sk.tabs.is_empty() {
            out.push(def("TABS", "", None));
            out.extend(sk.tabs[selected].blocks.iter().filter(shown).cloned());
        }
        out
    }

    fn landing_hide(self: &Rc<Self>, b: usize) {
        let Some(def) = LS.with(|l| l.borrow().defs.get(b).cloned()) else { return };
        let ui = self.ui();
        let app = ui.global::<App>();
        let Some(row) = app.get_landing_blocks().row_data(b).filter(|r| r.can_hide) else { return };
        {
            let mut st = self.st.borrow_mut();
            if !st.cfg.hidden_blocks.iter().any(|h| h.id == def.id) {
                st.cfg.hidden_blocks.push(crate::config::HiddenBlock { id: def.id.clone(), title: row.title.to_string() });
            }
            st.cfg.save();
            app.set_hidden_blocks(hidden_titles(&st.cfg).into());
        }
        app.set_landing_hover(-1);
        self.refresh_landing();
        self.toast(format!("Блок «{}» скрыт. Вернуть его можно в настройках", row.title));
    }

    pub(super) fn refresh_landing(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let page = app.get_page();
        let Some(net) = self.st.borrow().net.clone() else { return };
        let (title, skel) = match page {
            Page::Trends => ("Для вас и Тренды", Some("main")),
            Page::Nonmusic => ("Книги и подкасты", Some("non_music")),
            Page::Concerts => ("Концерты", None),
            _ => return,
        };
        app.set_landing_title(crate::i18n::tr(title).into());
        if page == Page::Concerts && app.get_concert_date_bg().size().width == 0 {
            let size = self.size_for(94.0);
            let w = self.ui.clone();
            self.images.replace(ImageTarget::ConcertDate, &crate::api::pic(DATE_BG, size), size, move |img| {
                if let Some(ui) = w.upgrade() {
                    ui.global::<App>().set_concert_date_bg(img.clone());
                }
            });
        }
        app.set_landing_location(page == Page::Concerts);

        let skeleton = |id: &str| {
            let key = format!("skeleton:{id}");
            if net.peek(&key).is_none() {
                let shown = LS.with(|l| {
                    let l = l.borrow();
                    l.skeleton.clone().filter(|_| l.page == Some(page))
                });
                if let Some(data) = shown { return Some(Ok(data)); }
            }
            net.get(&key)
        };
        let sk_data = match skel {
            Some(id) => match skeleton(id) {
                None => {
                    app.set_landing_loading(true);
                    return;
                }
                Some(Err(e)) => {
                    app.set_landing_loading(false);
                    self.toast(format!("Не удалось загрузить страницу: {e}"));
                    return;
                }
                Some(Ok(d)) => Some(d),
            },
            None => None,
        };
        app.set_landing_loading(false);
        let sk = sk_data.as_deref().and_then(|d| match d {
            Data::Skeleton(s) => Some(s),
            _ => None,
        });

        // Новая страница, новый скелет или другая вкладка — модель собирается заново.
        let selected = sk.map_or(0, |sk| {
            let key = format!("{page:?}");
            LS.with(|l| l.borrow().tab.get(&key).copied()).unwrap_or(sk.selected).min(sk.tabs.len().saturating_sub(1))
        });
        let defs = self.landing_defs(page, sk, selected);
        let same = LS.with(|l| {
            let l = l.borrow();
            l.page == Some(page)
                && l.model.is_some()
                && match (&l.skeleton, &sk_data) {
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    (None, None) => true,
                    _ => false,
                }
                && app.get_landing_tab() == selected as i32 && l.defs == defs
        });
        if !same {
            LS.with(|l| l.borrow_mut().windows.clear());
            self.release_feed_images();
            let mut active: Vec<_> = defs.iter().filter_map(Self::landing_key).collect();
            if let Some(id) = skel { active.push(format!("skeleton:{id}")); }
            net.retain_landing(&active);
            for key in &active { net.retry_failed(key); }
            app.set_landing_tab(selected as i32);
            if let Some(sk) = sk {
                let tabs: Vec<LTab> = sk.tabs.iter().map(|t| LTab { title: crate::i18n::tr(&t.title).into(), subtitle: t.subtitle.clone().into(), ..Default::default() }).collect();
                let tabs_model = Rc::new(VecModel::from(tabs));
                for (i, t) in sk.tabs.iter().enumerate() {
                    self.load_cover(&tabs_model, i, t.covers.first().map(|s| s.as_str()), 36.0, |r, img| r.cover = img);
                    self.load_cover(&tabs_model, i, t.covers.get(1).map(|s| s.as_str()), 36.0, |r, img| r.cover2 = img);
                }
                app.set_landing_tabs(ModelRc::from(tabs_model));
            } else {
                app.set_landing_tabs(ModelRc::default());
            }
            let rows: Vec<LBlock> = defs
                .iter()
                .map(|d| LBlock {
                    kind: if d.kind == "TABS" {
                        "TABS".into()
                    } else if d.uri.is_some() {
                        "LOADING".into()
                    } else {
                        SharedString::new()
                    },
                    ..Default::default()
                })
                .collect();
            let model = Rc::new(VecModel::from(rows));
            app.set_landing_blocks(ModelRc::from(model.clone()));
            LS.with(|l| {
                let mut l = l.borrow_mut();
                l.page = Some(page);
                l.skeleton = sk_data.clone();
                l.shown = vec![None; defs.len()];
                l.cards = vec![CardSelection::default(); defs.len()];
                l.windows = (0..defs.len()).map(|_| Rc::default()).collect();
                l.defs = defs.clone();
                l.model = Some(model);
            });
        }

        // Первые блоки грузятся сразу, остальные — по мере того, как приходят верхние,
        // чтобы не открывать два десятка соединений за раз.
        let mut pending = 0;
        for (i, def) in defs.iter().enumerate() {
            let Some(key) = Self::landing_key(def) else { continue };
            if net.peek(&key).is_none() && (pending >= 6 || LS.with(|l| l.borrow().shown[i].is_some())) {
                continue;
            }
            match net.get(&key) {
                None => pending += 1,
                Some(Err(_)) => {
                    let changed = LS.with(|l| {
                        let mut l = l.borrow_mut();
                        let previous = l.shown[i].take();
                        previous.is_some() || l.model.as_ref().and_then(|m| m.row_data(i)).is_some_and(|r| !r.kind.is_empty())
                    });
                    if changed { self.landing_set(i, def, None); }
                }
                Some(Ok(data)) => {
                    let same = LS.with(|l| l.borrow().shown.get(i).and_then(|s| s.clone()).is_some_and(|s| Arc::ptr_eq(&s, &data)));
                    if !same {
                        LS.with(|l| l.borrow_mut().shown[i] = Some(data.clone()));
                        if let Data::Block(b) = &*data {
                            self.landing_set(i, def, Some(b));
                        }
                    }
                }
            }
        }
    }

    /// Строка модели для блока `i`. `None` — блок не загрузился, он прячется.
    fn landing_set(self: &Rc<Self>, i: usize, def: &BlockDef, b: Option<&Block>) {
        let Some(model) = LS.with(|l| l.borrow().model.clone()) else { return };
        let revision = LS.with(|l| {
            let mut l = l.borrow_mut();
            l.windows[i] = Rc::default();
            l.revision = l.revision.wrapping_add(1);
            l.revision
        });
        if let Some(old) = model.row_data(i).filter(|row| row.ready) {
            self.release_block_images(&old);
        }
        let empty = || {
            LS.with(|l| {
                let mut l = l.borrow_mut();
                l.cards[i] = CardSelection::default();
            });
            LBlock::default()
        };
        let Some(b) = b.filter(|b| !is_empty(b)) else {
            model.set_row_data(i, empty());
            return;
        };
        let mut kind = view_kind(&def.kind).to_string();
        let tab = if b.tabs.is_empty() {
            0
        } else {
            LS.with(|l| l.borrow().sub.get(&Self::selector_key(def)).copied()).unwrap_or(0).min(b.tabs.len() - 1)
        };
        let mut selection = CardSelection { tab, indices: Vec::new() };
        let source = selection.source(b);
        if matches!(def.kind.as_str(), "CONCERTS_BIG" | "CONCERTS_GRID") {
            let app = self.ui();
            let app = app.global::<App>();
            let (selected, options) = LS.with(|l| {
                let mut l = l.borrow_mut();
                let mut cities: Vec<&str> = source.iter().map(|card| card.sub2.as_str()).filter(|city| !city.is_empty()).collect();
                cities.sort_unstable();
                cities.dedup();
                let options = if l.concert_cities != cities {
                    if !cities.contains(&l.concert_city.as_str()) { l.concert_city.clear(); }
                    l.concert_cities = cities.into_iter().map(String::from).collect();
                    Some(city_options(&l.concert_cities, &l.concert_query))
                } else {
                    None
                };
                (l.concert_city.clone(), options)
            });
            let matching = source.iter().enumerate()
                .filter(|(_, c)| selected.is_empty() || c.sub2 == selected)
                .map(|(i, _)| i);
            selection.indices = if def.kind == "CONCERTS_BIG" {
                matching.take(5).collect()
            } else {
                matching.skip(5).collect()
            };
            app.set_concert_city(selected.into());
            if let Some(options) = options {
                app.set_concert_cities(options);
            }
        } else {
            selection.indices = (0..source.len()).collect();
        }
        if selection.indices.is_empty() && b.tracks.is_empty() && b.banner.is_none() {
            model.set_row_data(i, empty());
            return;
        }
        if kind == "SPECIAL" && b.banner.is_none() {
            kind = String::new();
        }

        let rows: Vec<LCard> = selection.indices
            .iter()
            .map(|&index| {
                let c = &source[index];
                let (month, day, weekday) = c.date.clone().unwrap_or_default();
                LCard {
                    title: c.title.clone().into(),
                    subtitle: c.subtitle.clone().into(),
                    sub2: c.sub2.clone().into(),
                    extra: c.extra.clone().into(),
                    round: c.round,
                    explicit: c.explicit,
                    likes: c.likes.map(group_digits).unwrap_or_default().into(),
                    bg: color(c.bg),
                    bg2: color(c.bg2.or(c.bg)),
                    fg: color(c.fg.or(Some([255, 255, 255]))),
                    month: month.to_uppercase().into(),
                    day: day.into(),
                    weekday: weekday.to_uppercase().into(),
                    progress: c.progress.unwrap_or(-1.0),
                    pos: if c.pos > 0 { c.pos.to_string().into() } else { SharedString::new() },
                    trend: c.trend,
                    ..Default::default()
                }
            })
            .collect();
        let cards_model = Rc::new(VecModel::from(rows));
        let tabs_model = Rc::new(VecModel::from(b.tabs.iter().map(|t| LTab { title: t.0.as_str().into(), ..Default::default() }).collect::<Vec<_>>()));
        for (k, t) in b.tabs.iter().enumerate() {
            self.load_cover(&tabs_model, k, t.1.as_deref(), 32.0, |r, img| r.cover = img);
        }

        let (chart, track_items) = if def.kind == "CHART_TRACKS" {
            (self.chart_model(b), ModelRc::default())
        } else {
            let items = b.tracks.iter().map(|t| self.track_item(t)).collect::<Vec<_>>();
            (ModelRc::default(), ModelRc::from(Rc::new(VecModel::from(items))))
        };

        let banner = b.banner.clone().unwrap_or_default();
        let title = match def.kind.as_str() {
            "SPECIAL" => banner.title.clone(),
            // У блока нет заголовка в скелете: оригинал берёт его из словаря.
            "CONTINUE_LISTEN" if def.title.is_empty() => "Продолжить слушать".to_string(),
            "ARTIST_RECOMMENDATIONS_PROMO" | "SIMPLE_ARTIST_RECOMMENDATIONS_PROMO" if def.title.is_empty() => "Артист рекомендует".to_string(),
            _ => def.title.clone(),
        };
        let desc = if def.kind == "SPECIAL" { banner.subtitle.clone() } else { def.desc.clone() };
        let more = def.more || b.target.is_some() || def.kind == "CHART_TRACKS";
        // На странице «Концерты» два блока и есть вся страница, их не прячем.
        let can_hide = !def.id.is_empty() && !title.is_empty() && !matches!(def.kind.as_str(), "CONCERTS_BIG" | "CONCERTS_GRID");
        let row = LBlock {
            revision,
            kind: kind.into(),
            title: crate::i18n::tr(&title).into(),
            desc: desc.into(),
            more,
            can_hide,
            tabs: ModelRc::from(tabs_model),
            tab: tab as i32,
            cards: ModelRc::from(cards_model.clone()),
            tracks: track_items,
            chart,
            ready: true,
            button: banner.button.clone().into(),
            button_bg: color(banner.button_bg.or(Some([255, 255, 0]))),
            button_fg: color(banner.button_fg.or(Some([0, 0, 0]))),
            ink: if self.st.borrow().dark { Color::from_rgb_u8(255, 255, 255) } else { color(banner.text.or(Some([0, 0, 0]))) },
            ad: banner.ad,
            ..Default::default()
        };
        LS.with(|l| l.borrow_mut().cards[i] = selection);
        model.set_row_data(i, row);
        if matches!(def.kind.as_str(), "LIKES_AND_HISTORY" | "CONTINUE_LISTEN" | "NEUROMUSIC") {
            self.visible_landing(i, revision, 0, cards_model.row_count() as i32);
        }
        // Обложка в заголовке блока и картинка баннера.
        let cover = if def.kind == "SPECIAL" { banner.image.clone() } else { b.cover.clone() };
        if let Some(uri) = cover {
            let css = if def.kind == "SPECIAL" { 211.0 } else { 58.0 };
            let size = self.size_for(css);
            let weak = Rc::downgrade(&model);
            self.images.for_model(&cards_model, &crate::api::pic(&uri, size), size, move |img| {
                let Some(m) = weak.upgrade() else { return };
                if let Some(mut r) = m.row_data(i).filter(|row| row.revision == revision) {
                    r.cover = img.clone();
                    m.set_row_data(i, r);
                }
            });
        }
    }

    pub(super) fn reset_landing(&self) {
        LS.with(|l| *l.borrow_mut() = LandingState::default());
        self.images.dismiss(ImageTarget::ConcertDate);
        self.release_feed_images();
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_concert_city(SharedString::new());
        app.set_concert_cities(ModelRc::default());
        app.set_concert_picker_open(false);
        app.set_chart_rows(ModelRc::default());
        app.set_landing_blocks(ModelRc::default());
        app.set_landing_tabs(ModelRc::default());
        app.set_landing_tab(0);
    }

    pub(super) fn release_landing(&self) {
        LS.with(|l| {
            let mut l = l.borrow_mut();
            l.model = None;
            l.page = None;
            l.defs.clear();
            l.skeleton = None;
            l.shown.clear();
            l.cards.clear();
            l.windows.clear();
        });
        self.images.dismiss(ImageTarget::ConcertDate);
        self.release_feed_images();
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_landing_blocks(ModelRc::default());
        app.set_landing_tabs(ModelRc::default());
        app.set_landing_loading(false);
        app.set_concert_picker_open(false);
        if let Some(net) = &self.st.borrow().net {
            if app.get_page() == Page::Chart { net.retain_landing(&[CHART.to_owned()]); }
            else { net.retain_landing(&[]); }
        }
    }

    fn landing_select_tab(self: &Rc<Self>, k: usize) {
        let ui = self.ui();
        let app = ui.global::<App>();
        if k >= app.get_landing_tabs().row_count() { return; }
        let page = app.get_page();
        LS.with(|l| {
            l.borrow_mut().tab.insert(format!("{page:?}"), k);
        });
        self.refresh_landing();
    }

    fn landing_subtab(self: &Rc<Self>, b: usize, k: usize) {
        let Some((def, data)) = LS.with(|l| {
            let l = l.borrow();
            Some((l.defs.get(b)?.clone(), l.shown.get(b)?.clone()?))
        }) else {
            return;
        };
        if let Data::Block(blk) = &*data {
            if k >= blk.tabs.len() { return; }
            LS.with(|l| l.borrow_mut().sub.insert(Self::selector_key(&def), k));
            self.landing_set(b, &def, Some(blk));
        }
    }

    fn landing_card(&self, b: usize, i: usize) -> Option<Card2> {
        LS.with(|l| l.borrow().card(b, i).cloned())
    }

    pub(super) fn open_landing_target(self: &Rc<Self>, target: &str, title: &str, play: bool) {
        let (kind, arg) = target.split_once(':').unwrap_or((target, ""));
        match kind {
            "likes" => self.navigate(Page::List, Some("likes".into()), true),
            "history" => self.navigate(Page::History, None, true),
            "station" => {
                let src = if arg == crate::api::WAVE { Source::Wave } else { Source::Seed { station: arg.to_string(), header: "Моя волна".into(), title: title.to_string() } };
                self.player.send(Cmd::Wave(src));
                self.start();
            }
            // Адрес из ответа сервера: открываем только https (см. client::browser_url).
            "url" => match crate::client::browser_url(arg) {
                Some(u) => sys::open_url(&u),
                None => crate::config::log(format!("ссылка не открыта: {arg}")),
            },
            "concert" => sys::open_url(&format!("https://music.yandex.ru/concert/{arg}")),
            "album" | "playlist" if play => self.request_list(target.to_owned(), None),
            "artist" if play => self.request_list(format!("artist-tracks:{arg}"), None),
            _ => self.open_target(target, title),
        }
    }

    fn landing_open(self: &Rc<Self>, b: usize, i: usize, play: bool) {
        let kind = LS.with(|l| l.borrow().defs.get(b).map(|d| d.kind.clone())).unwrap_or_default();
        // Треки в колонках: клик — играть с этого трека.
        if matches!(
            kind.as_str(),
            "SMART_OPEN_PLAYLIST" | "OPEN_PLAYLIST" | "NON_MUSIC_OPEN_PLAYLIST" | "CHART_TRACKS"
        ) {
            let Some(tracks) = LS.with(|l| l.borrow().tracks(Some(b)).cloned()) else {
                return;
            };
            let title = LS
                .with(|l| l.borrow().defs.get(b).map(|d| d.title.clone()))
                .unwrap_or_default();
            let id = LS.with(|l| {
                let l = l.borrow();
                l.shown.get(b).cloned().flatten().and_then(|d| match &*d {
                    Data::Block(x) => x.target.clone(),
                    _ => None,
                })
            });
            let id = id.unwrap_or_default();
            let id = id.trim_start_matches("playlist:").to_string();
            let id = if kind == "CHART_TRACKS" { "414787002:1076".to_string() } else { id };
            return self.play_tracks(tracks, i, ListKind::Playlist, &id, &title);
        }
        if kind == "SPECIAL" {
            let url = LS.with(|l| {
                let l = l.borrow();
                l.shown.get(b).cloned().flatten().and_then(|d| match &*d {
                    Data::Block(x) => x.banner.as_ref().map(|bn| bn.url.clone()),
                    _ => None,
                })
            });
            if let Some(u) = url.filter(|u| !u.is_empty()) {
                match crate::client::browser_url(&u) {
                    Some(safe) => sys::open_url(&safe),
                    None => crate::config::log(format!("ссылка баннера не открыта: {u}")),
                }
            }
            return;
        }
        let Some(c) = self.landing_card(b, i) else { return };
        let play = play || matches!(kind.as_str(), "SETS_BY_WAVES" | "WAVES" | "NEUROMUSIC");
        self.open_landing_target(&c.target, &c.title, play);
    }

    fn landing_header(self: &Rc<Self>, b: usize) {
        let Some((def, data)) = LS.with(|l| {
            let l = l.borrow();
            Some((l.defs.get(b)?.clone(), l.shown.get(b)?.clone()?))
        }) else {
            return;
        };
        let Data::Block(blk) = &*data else { return };
        if def.kind == "CHART_TRACKS" {
            return self.navigate(Page::Chart, None, true);
        }
        if let Some(t) = &blk.target {
            return self.open_target(t, &def.title);
        }
        // «Смотреть всё»: карточки блока сеткой.
        let Some((tab, cards)) = LS.with(|l| {
            let l = l.borrow();
            let selection = l.cards.get(b)?;
            let source = selection.source(blk);
            let cards = selection.indices.iter().filter_map(|&i| source.get(i)).map(|c| Card {
                title: c.title.clone(), subtitle: c.subtitle.clone(), year: c.sub2.clone(), likes: c.likes,
                covers: c.covers.clone(), round: c.round, explicit: c.explicit, target: c.target.clone(),
            }).collect::<Vec<_>>();
            Some((selection.tab, cards))
        }) else { return };
        let key = format!("landing-{tab}:{}", Self::selector_key(&def));
        self.st.borrow_mut().grids.insert(key.clone(), GridPage {
            title: def.title.clone(), cards: Some(cards.into()),
        });
        self.navigate(Page::Grid, Some(key), true);
    }

    pub(super) fn landing_track(&self, block: &str, i: usize) -> Option<Track> {
        let index = if block == "chart-page" { None } else { Some(block.strip_prefix('L')?.parse().ok()?) };
        LS.with(|l| l.borrow().tracks(index)?.get(i).cloned())
    }

    fn landing_like(self: &Rc<Self>, b: usize, i: usize) {
        let Some(t) = self.landing_track(&format!("L{b}"), i) else { return };
        self.like(t);
    }

    // ---------- чарт ----------

    pub(super) fn refresh_chart(self: &Rc<Self>) {
        let ui = self.ui();
        let app = ui.global::<App>();
        let Some(net) = self.st.borrow().net.clone() else { return };
        match net.get(CHART) {
            None => app.set_chart_loading(true),
            Some(Err(e)) => {
                app.set_chart_loading(false);
                self.toast(format!("Не удалось загрузить чарт: {e}"));
            }
            Some(Ok(data)) => {
                app.set_chart_loading(false);
                if LS.with(|l| l.borrow().chart_shown.as_ref().is_some_and(|d| Arc::ptr_eq(d, &data))) {
                    return;
                }
                let Data::Block(b) = &*data else { return };
                let rows = self.chart_model(b);
                LS.with(|l| {
                    let mut l = l.borrow_mut();
                    l.chart_shown = Some(data.clone());
                    l.chart_window = Rc::default();
                });
                self.images.prune();
                app.set_chart_rows(rows);
                app.set_chart_revision(app.get_chart_revision().wrapping_add(1));
            }
        }
    }

    pub(super) fn release_chart(&self) {
        LS.with(|l| {
            let mut l = l.borrow_mut();
            l.chart_shown = None;
            l.chart_window = Rc::default();
        });
        self.images.prune();
        if let Some(net) = &self.st.borrow().net { net.retain_landing(&[]); }
        let ui = self.ui();
        let app = ui.global::<App>();
        app.set_chart_loading(false);
        app.set_chart_rows(ModelRc::default());
    }
}

/// Маски «билета» у карточек концертов и жёлтое пятно под датой — из установленного приложения.
pub(super) fn load_concert_assets(app: &App) {
    let dir = "app/_next/static/media";
    let path_of = |svg: &str| -> Option<String> {
        let i = svg.find(" d=\"")? + 4;
        let j = svg[i..].find('"')? + i;
        Some(svg[i..j].to_string())
    };
    if let Some(mut asar) = crate::assets::Asar::open() {
        for name in asar.list(dir) {
            let small = name.starts_with("mask.") && name.ends_with(".svg");
            let top = name.starts_with("top-concerts-mask.") && name.ends_with(".svg");
            if !small && !top {
                continue;
            }
            let Some(bytes) = asar.read(&format!("{dir}/{name}")) else { continue };
            let svg = String::from_utf8_lossy(&bytes);
            if top {
                if let Some(p) = path_of(&svg) {
                    app.set_concert_mask_top(p.into());
                }
            } else if svg.contains("width=\"164\"") {
                if let Some(p) = path_of(&svg) {
                    app.set_concert_mask(p.into());
                }
            }
        }
    }
}

pub(super) fn register(app: &App) {
    app.on_visible_landing(|block, revision, first, last| {
        with_ctx(|ctx| ctx.visible_landing(block as usize, revision, first, last))
    });
    app.on_visible_chart(|first, last| with_ctx(|ctx| ctx.visible_chart(first, last)));
    app.on_concert_search(|query| with_ctx(|ctx| {
        let cities = LS.with(|l| {
            let mut l = l.borrow_mut();
            l.concert_query = query.to_string();
            city_options(&l.concert_cities, &l.concert_query)
        });
        ctx.ui().global::<App>().set_concert_cities(cities);
    }));
    app.on_concert_select(|city| with_ctx(|ctx| {
        let changed = LS.with(|l| {
            let mut l = l.borrow_mut();
            if l.page != Some(Page::Concerts) || l.concert_city == city.as_str()
                || (!city.is_empty() && !l.concert_cities.iter().any(|name| name == city.as_str())) {
                return false;
            }
            l.concert_city = city.to_string();
            l.shown.fill(None);
            true
        });
        ctx.ui().global::<App>().set_concert_picker_open(false);
        if changed {
            ctx.refresh_landing();
        }
    }));
    app.on_landing_select_tab(|k| with_ctx(|c| c.landing_select_tab(k as usize)));
    app.on_landing_subtab(|b, k| with_ctx(|c| c.landing_subtab(b as usize, k as usize)));
    app.on_landing_open(|b, i| with_ctx(|c| c.landing_open(b as usize, i as usize, false)));
    app.on_landing_play(|b, i| with_ctx(|c| c.landing_open(b as usize, i as usize, true)));
    app.on_landing_like(|b, i| with_ctx(|c| c.landing_like(b as usize, i as usize)));
    app.on_landing_header(|b| with_ctx(|c| c.landing_header(b as usize)));
    app.on_landing_more(|b| with_ctx(|c| c.landing_header(b as usize)));
    app.on_landing_hide(|b| with_ctx(|c| c.landing_hide(b as usize)));
    app.on_chart_play(|i| {
        with_ctx(|c| {
            let Some(tracks) = LS.with(|l| l.borrow().tracks(None).cloned()) else {
                return;
            };
            c.play_tracks(
                tracks,
                i as usize,
                ListKind::Playlist,
                "414787002:1076",
                "Чарт",
            );
        })
    });
    app.on_chart_like(|i| {
        with_ctx(|c| {
            let Some(t) = c.landing_track("chart-page", i as usize) else { return };
            c.like(t);
        })
    });
}
