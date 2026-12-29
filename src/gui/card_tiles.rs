use super::*;

pub(super) fn item(c: &Card) -> CardItem {
    CardItem {
        title: c.title.as_str().into(),
        subtitle: c.subtitle.as_str().into(),
        round: c.round,
        year: c.year.as_str().into(),
        likes: c.likes.map(group_digits).unwrap_or_default().into(),
        explicit: c.explicit,
        ..Default::default()
    }
}

pub(super) struct Shelf {
    pub(super) cards: Rc<[Card]>,
    pub(super) rows: ModelRc<CardItem>,
    view: Rc<crate::images::ImageWindow>,
    size: f32,
}

impl Shelf {
    pub(super) fn new(cards: &[Card], size: f32) -> Rc<Self> {
        let rows = ModelRc::from(Rc::new(VecModel::from(
            cards.iter().map(item).collect::<Vec<_>>(),
        )));
        Rc::new(Self {
            cards: cards.into(),
            rows,
            view: Rc::default(),
            size,
        })
    }
}

impl Ctx {
    pub(super) fn visible_shelf(&self, block: &str, first: i32, last: i32) {
        let Some(shelf) = self.st.borrow().cards.get(block).cloned() else {
            return;
        };
        let full = self.size_for(shelf.size);
        let small = self.size_for(shelf.size * 0.6);
        let stacked = block == "search-mixes";
        self.set_artwork_range(
            &shelf.view,
            shelf.rows.clone(),
            (first, last),
            |index| {
                let covers = &shelf.cards[index].covers;
                std::array::from_fn(|i| {
                    if i > 0 && !stacked {
                        return None;
                    }
                    let uri = covers.get(i).filter(|s| !s.is_empty())?;
                    let px = if i == 0 { full } else { small };
                    Some((crate::api::pic(uri, px), px))
                })
            },
            |item| [&mut item.cover, &mut item.cover2, &mut item.cover3],
        );
    }
}

pub(super) struct Tiles {
    block: &'static str,
    cards: Rc<[Card]>,
    rows: Rc<VecModel<CardItem>>,
    visible: Cell<(usize, usize)>,
}

impl Tiles {
    fn new(block: &'static str, cards: Rc<[Card]>) -> Rc<Self> {
        let rows = Rc::new(VecModel::from(cards.iter().map(item).collect::<Vec<_>>()));
        Rc::new(Self {
            block,
            cards,
            rows,
            visible: Cell::new((0, 0)),
        })
    }

    pub(super) fn get(&self, block: &str, index: usize) -> Option<&Card> {
        if self.block != block {
            return None;
        }
        self.cards.get(index)
    }

    fn set_range(&self, first: i32, last: i32) -> Option<std::ops::Range<usize>> {
        let len = self.cards.len();
        let start = (first.max(0) as usize).min(len);
        let end = (last.max(0) as usize).clamp(start, len);
        let (a, b) = self.visible.replace((start, end));
        if (a, b) == (start, end) {
            return None;
        }
        let visible = start..end;
        for i in (a..b).filter(|i| !visible.contains(i)) {
            if let Some(mut item) = self.rows.row_data(i).filter(|v| v.cover.size().width > 0) {
                item.cover = Image::default();
                self.rows.set_row_data(i, item);
            }
        }
        Some(visible)
    }

    fn apply(&self, index: usize, image: &Image) {
        let (start, end) = self.visible.get();
        if (start..end).contains(&index) {
            if let Some(mut row) = self.rows.row_data(index) {
                row.cover = image.clone();
                self.rows.set_row_data(index, row);
            }
        }
    }
}

impl Ctx {
    pub(super) fn set_tiles(&self, block: &'static str, cards: Rc<[Card]>) {
        self.images.keep_rows(0..0);
        let tiles = Tiles::new(block, cards);
        let model = ModelRc::from(tiles.rows.clone());
        self.st.borrow_mut().tiles = Some(tiles);
        let ui = self.ui();
        let app = ui.global::<App>();
        match block {
            "grid" => app.set_grid_cards(model),
            "my-artists" => app.set_my_artists(model),
            _ => return,
        }
        app.set_cards_revision(app.get_cards_revision().wrapping_add(1));
    }

    pub(super) fn visible_cards(&self, block: &str, first: i32, last: i32) {
        let Some(tiles) = self.st.borrow().tiles.clone().filter(|v| v.block == block) else {
            return;
        };
        let Some(range) = tiles.set_range(first, last) else {
            return;
        };
        self.images.keep_rows(range.clone());
        let px = self.size_for(if block == "grid" { 204.0 } else { 178.0 });
        for i in range {
            let Some(uri) = tiles.cards[i].covers.first().filter(|s| !s.is_empty()) else {
                continue;
            };
            if tiles
                .rows
                .row_data(i)
                .is_some_and(|item| item.cover.size().width > 0)
            {
                continue;
            }
            let weak = Rc::downgrade(&tiles);
            self.images
                .row(i, &crate::api::pic(uri, px), px, move |img| {
                    if let Some(tiles) = weak.upgrade() {
                        tiles.apply(i, img);
                    }
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_visible_tiles_keep_covers_and_late_results_do_not_restore_them() {
        let cards = (0..1000)
            .map(|i| Card {
                title: i.to_string(),
                subtitle: String::new(),
                year: String::new(),
                likes: None,
                covers: Vec::new(),
                round: true,
                explicit: false,
                target: format!("artist:{i}"),
            })
            .collect();
        let tiles = Tiles::new("my-artists", cards);
        let image = Image::from_rgba8(SharedPixelBuffer::new(1, 1));
        for start in (0..1000).step_by(5) {
            let range = tiles.set_range(start, start + 20).unwrap();
            assert!(tiles.set_range(start, start + 20).is_none());
            for i in range.clone() {
                tiles.apply(i, &image);
            }
            tiles.apply(0, &image);
            let held: Vec<_> = (0..1000)
                .filter(|&i| tiles.rows.row_data(i).unwrap().cover.size().width > 0)
                .collect();
            assert_eq!(held, range.collect::<Vec<_>>());
        }
        assert_eq!(tiles.get("my-artists", 939).unwrap().target, "artist:939");
        assert!(tiles.get("grid", 939).is_none());
        assert!(tiles.get("my-artists", 1000).is_none());
        assert_eq!(tiles.set_range(55, -1), Some(55..55));
    }
}
