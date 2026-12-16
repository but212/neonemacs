//! Undo log in groups, kept in memory.

use crate::eol::Eol;
use crate::{Doc, Replace, compact_small};
use alloc::boxed::Box;
use alloc::vec::Vec;

/// Stack-allocated byte buffer of at most 16 bytes for small inline edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InlineBytes {
    len: u8,
    bytes: [u8; 16],
}

impl InlineBytes {
    /// Wraps `src` if `src.len() <= 16`.
    #[must_use]
    pub fn new(src: &[u8]) -> Option<Self> {
        if src.len() > 16 {
            return None;
        }
        let mut bytes = [0u8; 16];
        bytes[..src.len()].copy_from_slice(src);
        Some(Self {
            len: u8::try_from(src.len()).expect("len <= 16"),
            bytes,
        })
    }

    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.len as usize
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    /// Replaces `delete_len` bytes at `offset` with `insert`.
    Replace(Replace),
    /// Fast-path inline byte insertion (avoids allocating a `Doc` for small edits).
    InsertInline { offset: usize, data: InlineBytes },
    /// Changes the save encoding only. The text is unchanged.
    SetEol { from: Eol, to: Eol },
}

impl Edit {
    #[must_use]
    pub fn insert(pos: usize, bytes: impl AsRef<[u8]>) -> Self {
        let bytes = bytes.as_ref();
        if let Some(data) = InlineBytes::new(bytes) {
            return Self::InsertInline { offset: pos, data };
        }
        Self::Replace(Replace {
            offset: pos,
            delete_len: 0,
            insert: Doc::from_bytes(bytes),
        })
    }

    #[must_use]
    pub fn delete(pos: usize, len: usize) -> Self {
        Self::Replace(Replace {
            offset: pos,
            delete_len: len,
            insert: Doc::default(),
        })
    }

    #[must_use]
    pub const fn replace(offset: usize, delete_len: usize, insert: Doc) -> Self {
        Self::Replace(Replace {
            offset,
            delete_len,
            insert,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditSpan {
    Replace {
        pos: usize,
        removed: usize,
        inserted: usize,
    },
    SetEol,
}

impl EditSpan {
    pub(crate) const fn inverse(self) -> Self {
        match self {
            Self::Replace {
                pos,
                removed,
                inserted,
            } => Self::Replace {
                pos,
                removed: inserted,
                inserted: removed,
            },
            Self::SetEol => Self::SetEol,
        }
    }

    pub(crate) const fn remap(self, anchor: usize) -> usize {
        match self {
            Self::Replace {
                pos,
                removed,
                inserted,
            } if anchor > pos => {
                if anchor <= pos + removed {
                    pos
                } else {
                    anchor - removed + inserted
                }
            }
            _ => anchor,
        }
    }
}

/// A replayable edit and its logical span, which excludes UTF-8 seam bytes restored by the patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedEdit {
    pub(crate) edit: Edit,
    pub(crate) span: EditSpan,
}

impl RecordedEdit {
    fn size(&self) -> u64 {
        match (&self.edit, self.span) {
            (
                Edit::Replace(patch),
                EditSpan::Replace {
                    removed, inserted, ..
                },
            ) => {
                // Preserve the logical charge for cheap inverses, but do not undercount CoW storage.
                let logical = (removed as u64).saturating_add(inserted as u64);
                logical.max(patch.insert.backing_bytes() as u64)
            }
            (Edit::InsertInline { data, .. }, _) => data.len() as u64,
            _ => 0,
        }
    }
}

impl From<Edit> for RecordedEdit {
    fn from(edit: Edit) -> Self {
        let span = match &edit {
            Edit::Replace(r) => EditSpan::Replace {
                pos: r.offset,
                removed: r.delete_len,
                inserted: r.insert.total_bytes(),
            },
            Edit::InsertInline { offset, data } => EditSpan::Replace {
                pos: *offset,
                removed: 0,
                inserted: data.len(),
            },
            Edit::SetEol { .. } => EditSpan::SetEol,
        };
        Self { edit, span }
    }
}

/// A pair of forward and inverse edits for reversible tree navigation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoEntry(UndoRepr);

const _: () = assert!(core::mem::size_of::<UndoEntry>() < 64);

#[derive(Debug, Clone, PartialEq, Eq)]
enum UndoRepr {
    /// Inline insertion of at most 16 bytes with no UTF-8 seam merge.
    InsertInline { offset: usize, data: InlineBytes },
    /// Pure insertion with no UTF-8 seam merge.
    Insert { offset: usize, text: Doc },
    /// Pure deletion with no UTF-8 seam merge.
    Delete { offset: usize, removed: Doc },
    /// Save-encoding change only.
    SetEol { from: Eol, to: Eol },
    /// Simultaneous replacement, UTF-8 seam-merged edit, or non-canonical pair.
    Pair(Box<(RecordedEdit, RecordedEdit)>),
}

impl UndoEntry {
    fn from_pair(mut forward: RecordedEdit, mut inverse: RecordedEdit) -> Self {
        if let Edit::Replace(patch) = &mut forward.edit {
            patch.insert = compact_small(core::mem::take(&mut patch.insert));
        }
        if let Edit::Replace(patch) = &mut inverse.edit {
            patch.insert = compact_small(core::mem::take(&mut patch.insert));
        }

        let repr = match (&forward.edit, forward.span, &inverse.edit, inverse.span) {
            (
                Edit::InsertInline { offset, data },
                EditSpan::Replace {
                    pos,
                    removed: 0,
                    inserted,
                },
                Edit::Replace(inv),
                EditSpan::Replace {
                    pos: inv_pos,
                    removed: inv_removed,
                    inserted: 0,
                },
            ) if pos == *offset
                && inserted == data.len()
                && inv.offset == *offset
                && inv.delete_len == data.len()
                && inv.insert.total_bytes() == 0
                && inv_pos == *offset
                && inv_removed == data.len() =>
            {
                UndoRepr::InsertInline {
                    offset: *offset,
                    data: *data,
                }
            }
            (
                Edit::SetEol { from, to },
                EditSpan::SetEol,
                Edit::SetEol {
                    from: inv_from,
                    to: inv_to,
                },
                EditSpan::SetEol,
            ) if *inv_from == *to && *inv_to == *from => UndoRepr::SetEol {
                from: *from,
                to: *to,
            },
            (
                Edit::Replace(fwd),
                EditSpan::Replace {
                    pos,
                    removed: 0,
                    inserted,
                },
                Edit::Replace(inv),
                EditSpan::Replace {
                    pos: inv_pos,
                    removed: inv_removed,
                    inserted: 0,
                },
            ) if fwd.delete_len == 0
                && pos == fwd.offset
                && inserted == fwd.insert.total_bytes()
                && inv.offset == fwd.offset
                && inv.delete_len == inserted
                && inv.insert.total_bytes() == 0
                && inv_pos == fwd.offset
                && inv_removed == inserted =>
            {
                UndoRepr::Insert {
                    offset: fwd.offset,
                    text: fwd.insert.clone(),
                }
            }
            (
                Edit::Replace(fwd),
                EditSpan::Replace {
                    pos,
                    removed,
                    inserted: 0,
                },
                Edit::Replace(inv),
                EditSpan::Replace {
                    pos: inv_pos,
                    removed: 0,
                    inserted: inv_inserted,
                },
            ) if fwd.insert.total_bytes() == 0
                && pos == fwd.offset
                && removed == fwd.delete_len
                && inv.offset == fwd.offset
                && inv.delete_len == 0
                && inv_inserted == inv.insert.total_bytes()
                && inv_inserted == fwd.delete_len
                && inv_pos == fwd.offset =>
            {
                UndoRepr::Delete {
                    offset: fwd.offset,
                    removed: inv.insert.clone(),
                }
            }
            _ => UndoRepr::Pair(Box::new((forward, inverse))),
        };
        Self(repr)
    }

    pub(crate) fn forward(&self) -> RecordedEdit {
        match &self.0 {
            UndoRepr::InsertInline { offset, data } => RecordedEdit {
                edit: Edit::InsertInline {
                    offset: *offset,
                    data: *data,
                },
                span: EditSpan::Replace {
                    pos: *offset,
                    removed: 0,
                    inserted: data.len(),
                },
            },
            UndoRepr::Insert { offset, text } => {
                let inserted = text.total_bytes();
                RecordedEdit {
                    edit: Edit::replace(*offset, 0, text.clone()),
                    span: EditSpan::Replace {
                        pos: *offset,
                        removed: 0,
                        inserted,
                    },
                }
            }
            UndoRepr::Delete { offset, removed } => {
                let len = removed.total_bytes();
                RecordedEdit {
                    edit: Edit::delete(*offset, len),
                    span: EditSpan::Replace {
                        pos: *offset,
                        removed: len,
                        inserted: 0,
                    },
                }
            }
            UndoRepr::SetEol { from, to } => RecordedEdit {
                edit: Edit::SetEol {
                    from: *from,
                    to: *to,
                },
                span: EditSpan::SetEol,
            },
            UndoRepr::Pair(pair) => pair.0.clone(),
        }
    }

    pub(crate) fn inverse(&self) -> RecordedEdit {
        match &self.0 {
            UndoRepr::InsertInline { offset, data } => {
                let len = data.len();
                RecordedEdit {
                    edit: Edit::delete(*offset, len),
                    span: EditSpan::Replace {
                        pos: *offset,
                        removed: len,
                        inserted: 0,
                    },
                }
            }
            UndoRepr::Insert { offset, text } => {
                let len = text.total_bytes();
                RecordedEdit {
                    edit: Edit::delete(*offset, len),
                    span: EditSpan::Replace {
                        pos: *offset,
                        removed: len,
                        inserted: 0,
                    },
                }
            }
            UndoRepr::Delete { offset, removed } => {
                let len = removed.total_bytes();
                RecordedEdit {
                    edit: Edit::replace(*offset, 0, removed.clone()),
                    span: EditSpan::Replace {
                        pos: *offset,
                        removed: 0,
                        inserted: len,
                    },
                }
            }
            UndoRepr::SetEol { from, to } => RecordedEdit {
                edit: Edit::SetEol {
                    from: *to,
                    to: *from,
                },
                span: EditSpan::SetEol,
            },
            UndoRepr::Pair(pair) => pair.1.clone(),
        }
    }

    pub(crate) const fn is_set_eol(&self) -> bool {
        match &self.0 {
            UndoRepr::SetEol { .. } => true,
            UndoRepr::Pair(pair) => matches!(pair.0.edit, Edit::SetEol { .. }),
            _ => false,
        }
    }

    fn size(&self) -> u64 {
        match &self.0 {
            UndoRepr::InsertInline { data, .. } => data.len() as u64,
            UndoRepr::Insert { text, .. } => {
                let logical = text.total_bytes() as u64;
                logical.max(text.backing_bytes() as u64)
            }
            UndoRepr::Delete { removed, .. } => {
                let logical = removed.total_bytes() as u64;
                logical.max(removed.backing_bytes() as u64)
            }
            UndoRepr::SetEol { .. } => 0,
            UndoRepr::Pair(pair) => pair.0.size().max(pair.1.size()),
        }
    }
}

/// One undo unit in the undo tree: its edits, tree links, and the save epoch if opened on clean text (I-02).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    edits: Vec<UndoEntry>,
    clean_epoch: Option<u32>,
    parent: Option<usize>,
    children: Vec<usize>,
    active_child: Option<usize>,
    evicted: bool,
}

impl Group {
    #[must_use]
    pub fn edits(&self) -> &[UndoEntry] {
        &self.edits
    }

    #[must_use]
    pub fn children(&self) -> &[usize] {
        &self.children
    }

    /// The buffer's save epoch when this group opened on clean text, or `None` if it opened on
    /// modified text.
    #[must_use]
    pub const fn clean_epoch(&self) -> Option<u32> {
        self.clean_epoch
    }

    #[must_use]
    pub const fn is_evicted(&self) -> bool {
        self.evicted
    }

    fn size(&self) -> u64 {
        self.edits.iter().map(UndoEntry::size).sum()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UndoDir {
    Undo,
    Redo,
}

/// Edits grouped into a branching undo tree. `limit == 0` means unlimited history.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UndoLog {
    groups: Vec<Group>,
    active_root: Option<usize>,
    current: Option<usize>,
    open: bool,
    size: u64,
    next_evict: usize,
}

impl UndoLog {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            groups: Vec::new(),
            active_root: None,
            current: None,
            open: false,
            size: 0,
            next_evict: 0,
        }
    }

    #[must_use]
    pub fn groups(&self) -> &[Group] {
        &self.groups
    }

    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open
    }

    #[must_use]
    pub(crate) fn target(&self, dir: UndoDir) -> Option<usize> {
        let idx = match dir {
            UndoDir::Undo => self.current,
            UndoDir::Redo => match self.current {
                Some(idx) => self.groups[idx].active_child,
                None => self.active_root,
            },
        };
        idx.filter(|&i| !self.groups[i].evicted)
    }

    #[must_use]
    pub(crate) fn step(mut self, idx: usize, dir: UndoDir) -> Self {
        let parent = self.groups[idx].parent;
        if let Some(p) = parent {
            self.groups[p].active_child = Some(idx);
        } else {
            self.active_root = Some(idx);
        }
        self.current = match dir {
            UndoDir::Undo => parent,
            UndoDir::Redo => Some(idx),
        };
        self
    }

    /// Appends `(forward, inverse)` to the open group, or starts a new child group under `current`.
    /// `limit == 0` disables eviction (unlimited history).
    ///
    /// # Panics
    /// Panics if the open group cannot be accessed.
    #[must_use]
    pub fn record(
        mut self,
        forward: RecordedEdit,
        inverse: RecordedEdit,
        limit: usize,
        clean_epoch: Option<u32>,
    ) -> (Self, usize) {
        if !self.open {
            let new_idx = self.groups.len();
            let parent = self.current;
            self.groups.push(Group {
                edits: Vec::new(),
                clean_epoch,
                parent,
                children: Vec::new(),
                active_child: None,
                evicted: false,
            });
            if let Some(p) = parent {
                self.groups[p].children.push(new_idx);
                self.groups[p].active_child = Some(new_idx);
            } else {
                self.active_root = Some(new_idx);
            }
            self.current = Some(new_idx);
            self.open = true;
        }
        let idx = self.current.expect("open group exists");
        let entry = UndoEntry::from_pair(forward, inverse);
        self.size += entry.size();
        self.groups[idx].edits.push(entry);
        self.trim(limit)
    }

    /// Closes the open group and, when `limit > 0`, evicts oldest nodes if exceeding `limit`.
    #[must_use]
    pub fn close_with_limit(mut self, limit: usize) -> Self {
        self.open = false;
        if limit > 0 {
            self = self.trim(limit).0;
        }
        self
    }

    fn trim(mut self, limit: usize) -> (Self, usize) {
        if limit == 0 {
            return (self, 0);
        }
        let mut dropped = 0;
        let open_idx = if self.open { self.current } else { None };
        for idx in self.next_evict..self.groups.len() {
            if self.size <= limit as u64 {
                break;
            }
            if Some(idx) == open_idx {
                continue;
            }
            if !self.groups[idx].evicted {
                self.size -= self.groups[idx].size();
                self.groups[idx].evicted = true;
                self.groups[idx].edits.clear();
                self.groups[idx].edits.shrink_to_fit();
                dropped += 1;
            }
            if idx == self.next_evict {
                self.next_evict += 1;
            }
        }
        self.compact_evicted_prefix();
        (self, dropped)
    }

    fn compact_evicted_prefix(&mut self) {
        const COMPACT_THRESHOLD: usize = 64;
        let drop = self.next_evict;
        if drop < COMPACT_THRESHOLD || drop * 2 < self.groups.len() {
            return;
        }
        let advance_past_evicted = |mut idx: usize| -> Option<usize> {
            while idx < drop {
                idx = self.groups[idx].active_child?;
            }
            Some(idx - drop)
        };
        if let Some(cur) = self.current {
            if cur >= drop {
                self.current = Some(cur - drop);
                self.active_root = self.active_root.and_then(advance_past_evicted);
            } else {
                self.current = None;
                self.active_root = advance_past_evicted(cur);
            }
        } else {
            self.active_root = self.active_root.and_then(advance_past_evicted);
        }
        self.groups.drain(..drop);
        for g in &mut self.groups {
            g.parent = g.parent.and_then(|p| p.checked_sub(drop));
            g.active_child = g.active_child.and_then(|c| c.checked_sub(drop));
            g.children.retain_mut(|c| {
                let Some(next) = c.checked_sub(drop) else {
                    return false;
                };
                *c = next;
                true
            });
        }
        self.next_evict = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insert(pos: usize, s: &str) -> RecordedEdit {
        Edit::insert(pos, s.as_bytes()).into()
    }

    #[test]
    fn doc_apply_inverse_is_involution() {
        let doc = Doc::from_bytes(b"hello world");
        let patches = [
            Replace {
                offset: 2,
                delete_len: 0,
                insert: Doc::from_bytes(b"ab"),
            },
            Replace {
                offset: 2,
                delete_len: 2,
                insert: Doc::default(),
            },
            Replace {
                offset: 1,
                delete_len: 1,
                insert: Doc::from_bytes(b"yz"),
            },
        ];
        for p in patches {
            let (next, inv) = doc.clone().apply(p.clone()).unwrap();
            let (restored, inv2) = next.apply(inv).unwrap();
            assert_eq!(restored, doc);
            assert_eq!(inv2, p);
        }
    }

    #[test]
    fn groups_close_explicitly() {
        let (log, _) = UndoLog::new().record(insert(0, "a"), insert(0, "a"), 1 << 20, None);
        let (log, _) = log.record(insert(1, "b"), insert(1, "b"), 1 << 20, None);
        assert_eq!(log.groups().len(), 1);
        let (log, _) =
            log.close_with_limit(1 << 20)
                .record(insert(2, "c"), insert(2, "c"), 1 << 20, None);
        assert_eq!(log.groups().len(), 2);
    }

    #[test]
    fn limit_drops_oldest_groups() {
        let (log, _) = UndoLog::new().record(insert(0, "abc"), insert(0, "abc"), 4, None);
        let (log, dropped) =
            log.close_with_limit(4)
                .record(insert(0, "de"), insert(0, "de"), 4, None);
        assert_eq!(dropped, 1);
        let log = log.close_with_limit(4);
        assert!(log.groups()[0].is_evicted());
        assert!(!log.groups()[1].is_evicted());
    }

    /// Three groups of 4, 4 and 1 bytes. The first is dropped when the second opens (size 6 > limit),
    /// leaving 4; the third then brings the total to 5.
    fn trimmed_twice(limit: usize) -> (UndoLog, usize) {
        let (log, _) = UndoLog::new().record(insert(0, "aa"), insert(0, "aa"), limit, None);
        let (log, _) = log.record(insert(2, "aa"), insert(2, "aa"), limit, None);
        let (log, d1) =
            log.close_with_limit(limit)
                .record(insert(0, "bb"), insert(0, "bb"), limit, None);
        let (log, _) = log.record(insert(2, "bb"), insert(2, "bb"), limit, None);
        let (log, d2) =
            log.close_with_limit(limit)
                .record(insert(0, "c"), insert(0, "c"), limit, None);
        (log, d1 + d2)
    }

    #[test]
    fn a_dropped_group_leaves_exactly_its_own_size_out_of_the_total() {
        // Total after the drop is 4; with the third group 5 <= 5: nothing more is dropped.
        let (log, dropped) = trimmed_twice(5);
        assert_eq!(dropped, 1);
        assert_eq!(log.groups().iter().filter(|g| !g.is_evicted()).count(), 2);
        // Limit 4: 5 > 4, so the second group goes too.
        let (log, dropped) = trimmed_twice(4);
        assert_eq!(dropped, 2);
        assert_eq!(log.groups().iter().filter(|g| !g.is_evicted()).count(), 1);
    }

    #[test]
    fn close_with_limit_evicts_oversized_single_group_when_limit_positive() {
        let (log, _) = UndoLog::new().record(insert(0, "12345"), insert(0, "12345"), 4, None);
        assert_eq!(log.groups().len(), 1);
        let log = log.close_with_limit(4);
        assert!(log.groups()[0].is_evicted());

        let (exact, _) = UndoLog::new().record(insert(0, "1234"), insert(0, "1234"), 4, None);
        let exact = exact.close_with_limit(4);
        assert!(!exact.groups()[0].is_evicted());

        let (zero, _) = UndoLog::new().record(insert(0, "1234"), insert(0, "1234"), 0, None);
        let zero = zero.close_with_limit(0);
        assert!(!zero.groups()[0].is_evicted());
    }

    #[test]
    fn evicted_group_frees_edits_and_preserves_redo_to_surviving_child() {
        let (log, _) = UndoLog::new().record(insert(0, "abcd"), insert(0, "abcd"), 5, None);
        let (log, dropped) =
            log.close_with_limit(5)
                .record(insert(4, "ef"), insert(4, "ef"), 5, None);
        let log = log.close_with_limit(5);
        assert_eq!(dropped, 1);
        assert!(log.groups()[0].is_evicted());
        assert!(log.groups()[0].edits().is_empty());
        assert_eq!(log.groups()[0].edits.capacity(), 0);
        assert_eq!(log.target(UndoDir::Undo), Some(1));

        let log = log.step(1, UndoDir::Undo);
        assert_eq!(log.target(UndoDir::Undo), None);
        assert_eq!(log.target(UndoDir::Redo), Some(1));
    }

    #[test]
    fn pair_and_insert_charge_forward_backing_bytes() {
        let large = Doc::from_bytes(&alloc::vec![b'x'; 8192]);
        let slice = large.slice(0..4097).unwrap();
        assert_eq!(slice.backing_bytes(), 8192);

        let fwd = RecordedEdit::from(Edit::replace(0, 0, slice.clone()));
        let inv = RecordedEdit::from(Edit::delete(0, 4097));
        let (log, dropped) = UndoLog::new().record(fwd, inv, 5000, None);
        let log = log.close_with_limit(5000);
        assert_eq!(dropped, 0);
        assert!(log.groups()[0].is_evicted());

        let fwd_pair = RecordedEdit::from(Edit::replace(0, 1, slice));
        let inv_pair = RecordedEdit::from(Edit::replace(0, 4097, Doc::from_bytes(b"a")));
        let entry = UndoEntry::from_pair(fwd_pair, inv_pair);
        assert!(entry.size() >= 8192);
    }

    #[test]
    fn trim_compacts_evicted_prefix_to_bound_groups_len() {
        let mut log = UndoLog::new();
        for _ in 0..200 {
            let (next, _) = log.record(insert(0, "abcd"), insert(0, "abcd"), 4, None);
            log = next.close_with_limit(4);
        }
        assert!(log.groups().len() < 200);
        let target = log
            .target(UndoDir::Undo)
            .expect("latest 4-byte group survives");
        let log = log.step(target, UndoDir::Undo);
        assert_eq!(log.target(UndoDir::Undo), None);
        assert_eq!(log.target(UndoDir::Redo), Some(target));
    }
}
