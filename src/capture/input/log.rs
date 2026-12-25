//! A list that only grows, and can be copied in a moment however long it is.

use std::sync::Arc;

const CHUNK: usize = 256;

/// Full chunks are never touched again, so copies share them.
#[derive(Clone)]
pub(super) struct Log<T> {
    chunks: Vec<Arc<Vec<T>>>,
    /// The newest items; the last one may still change.
    tail: Vec<T>,
}

impl<T> Default for Log<T> {
    fn default() -> Self {
        Self {
            chunks: Vec::new(),
            tail: Vec::new(),
        }
    }
}

impl<T: Clone> Log<T> {
    pub(super) fn push(&mut self, item: T) {
        if self.tail.len() == CHUNK {
            self.chunks.push(Arc::new(std::mem::take(&mut self.tail)));
        }
        self.tail.push(item);
    }

    pub(super) fn last(&self) -> Option<&T> {
        self.tail.last()
    }

    pub(super) fn last_mut(&mut self) -> Option<&mut T> {
        self.tail.last_mut()
    }

    pub(super) fn pop(&mut self) -> Option<T> {
        let last = self.tail.pop();
        if self.tail.is_empty()
            && let Some(chunk) = self.chunks.pop()
        {
            self.tail = Arc::unwrap_or_clone(chunk);
        }
        last
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &T> {
        self.chunks
            .iter()
            .flat_map(|chunk| chunk.iter())
            .chain(&self.tail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_keeps_its_items_and_shares_all_but_the_newest() {
        let mut log = Log::default();
        for n in 0..1_000 {
            log.push(n);
        }
        let copy = log.clone();
        if let Some(last) = log.last_mut() {
            *last = 0;
        }
        log.push(1_000);
        assert!(copy.iter().copied().eq(0..1_000));
        assert_eq!((copy.last(), log.iter().count()), (Some(&999), 1_001));
        assert!(copy.tail.len() <= CHUNK);
        let mut shared = copy.chunks.iter().zip(&log.chunks);
        assert!(shared.all(|(ours, theirs)| Arc::ptr_eq(ours, theirs)));
        assert_eq!(log.pop(), Some(1_000));
        // Back into chunks that were full, without touching the copy.
        assert_eq!(log.pop(), Some(0));
        assert!((0..999).rev().all(|n| log.pop() == Some(n)));
        assert_eq!((log.pop(), copy.iter().count()), (None, 1_000));
    }
}
