use super::Track;
use std::sync::Arc;

#[derive(Clone, Default)]
pub(crate) struct TrackSequence {
    pub(super) source: Arc<[Track]>,
    order: Option<Arc<[usize]>>,
}

impl TrackSequence {
    pub(crate) fn ordered(source: Arc<[Track]>, order: Arc<[usize]>) -> Self {
        Self {
            source,
            order: Some(order),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.order
            .as_deref()
            .map_or(self.source.len(), <[usize]>::len)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn get(&self, index: usize) -> Option<&Track> {
        let index = match self.order.as_deref() {
            Some(order) => *order.get(index)?,
            None => index,
        };
        self.source.get(index)
    }

    pub(crate) fn iter(&self) -> impl ExactSizeIterator<Item = &Track> {
        (0..self.len()).map(|i| &self[i])
    }

    pub(crate) fn subset(&self, indices: impl Iterator<Item = usize>) -> Self {
        let order = indices
            .map(|i| self.order.as_ref().map_or(i, |order| order[i]))
            .collect();
        Self::ordered(self.source.clone(), order).for_playback()
    }

    pub(super) fn for_playback(self) -> Self {
        if self.source.len() > 512 && self.len() < self.source.len() / 4 {
            self.iter().cloned().collect()
        } else {
            self
        }
    }
}

impl std::ops::Index<usize> for TrackSequence {
    type Output = Track;

    fn index(&self, index: usize) -> &Self::Output {
        self.get(index).expect("track index out of bounds")
    }
}

impl From<Arc<[Track]>> for TrackSequence {
    fn from(source: Arc<[Track]>) -> Self {
        Self {
            source,
            order: None,
        }
    }
}

impl FromIterator<Track> for TrackSequence {
    fn from_iter<I: IntoIterator<Item = Track>>(iter: I) -> Self {
        Self::from(Arc::<[Track]>::from_iter(iter))
    }
}

impl From<Vec<Track>> for TrackSequence {
    fn from(tracks: Vec<Track>) -> Self {
        Self::from(Arc::<[Track]>::from(tracks))
    }
}
