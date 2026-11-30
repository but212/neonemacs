//! Documents group: the buffers, the window layout, and the kill ring (I-32).
//! Fields are visible only to `editor`.

use crate::{Doc, Replace};
use alloc::vec::Vec;

/// The kill ring: killed text, newest last, with ring rotation for `yank-pop`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KillRing {
    entries: Vec<Doc>,
}

impl KillRing {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    #[must_use]
    pub fn entries(&self) -> &[Doc] {
        &self.entries
    }

    /// Adds a new entry, then drops the oldest entries until at most `max` remain (I-26).
    #[must_use]
    pub fn push(mut self, doc: Doc, max: usize) -> Self {
        self.entries.push(doc);
        let excess = self.entries.len().saturating_sub(max);
        self.entries.drain(..excess);
        self
    }

    #[must_use]
    pub fn append_last(mut self, doc: Doc) -> Self {
        if let Some(last) = self.entries.last_mut() {
            let offset = last.total_bytes();
            if let Ok((merged, _)) = last.clone().apply(Replace {
                offset,
                delete_len: 0,
                insert: doc,
            }) {
                *last = merged;
            }
        } else {
            self.entries.push(doc);
        }
        self
    }

    #[must_use]
    pub fn rotate_right(mut self, n: usize) -> Self {
        if !self.entries.is_empty() {
            let len = self.entries.len();
            self.entries.rotate_right(n % len);
        }
        self
    }

    #[must_use]
    pub fn last(&self) -> Option<&Doc> {
        self.entries.last()
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;

    use super::*;

    #[test]
    fn push_drops_oldest_past_max_and_after_lowering_max() {
        let max = 120;
        let mut kr = KillRing::new();
        for i in 0..=max {
            kr = kr.push(Doc::from_bytes(i.to_string().as_bytes()), max);
        }
        assert_eq!(kr.len(), max);
        assert_eq!(kr.entries()[0], Doc::from_bytes(b"1"));
        assert_eq!(
            kr.last(),
            Some(&Doc::from_bytes(max.to_string().as_bytes()))
        );

        let kr = KillRing::new()
            .push(Doc::from_bytes(b"a"), 3)
            .push(Doc::from_bytes(b"b"), 3)
            .push(Doc::from_bytes(b"c"), 3);
        let kr = kr.push(Doc::from_bytes(b"d"), 2);
        assert_eq!(
            kr.entries(),
            &[Doc::from_bytes(b"c"), Doc::from_bytes(b"d")]
        );
    }
}
