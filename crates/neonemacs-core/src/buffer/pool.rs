//! `BufferPool` collection invariants (I-06, I-14, I-23, I-26).

use alloc::vec::Vec;

use super::{Buffer, BufferId, SCRATCH_NAME};
use crate::{Backing, Doc, Eol};

/// A collection of buffers enforcing the invariant that at least one buffer exists (I-06).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferPool {
    buffers: Vec<Buffer>,
    next_id: u32,
}

impl BufferPool {
    #[must_use]
    pub fn new(eol: Eol) -> Self {
        Self {
            buffers: Vec::new(),
            next_id: 0,
        }
        .add_scratch(eol)
        .0
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.buffers.len()
    }

    pub fn iter(&self) -> core::slice::Iter<'_, Buffer> {
        self.buffers.iter()
    }

    /// Returns the pool index of buffer `id`.
    ///
    /// # Panics
    /// Panics if `id` is not present in the pool (violating I-06).
    #[must_use]
    pub fn index_of(&self, id: BufferId) -> usize {
        self.buffers
            .iter()
            .position(|b| b.id == id)
            .expect("window refers to a live buffer (I-06)")
    }

    #[must_use]
    pub fn get_by_id(&self, id: BufferId) -> &Buffer {
        &self.buffers[self.index_of(id)]
    }

    /// Looks up a buffer that may have been closed since a host request was issued.
    #[must_use]
    pub fn find_by_id(&self, id: BufferId) -> Option<&Buffer> {
        self.buffers.iter().find(|b| b.id == id)
    }

    #[must_use]
    pub fn find_by_path(&self, path: &str) -> Option<&Buffer> {
        self.buffers.iter().find(|b| b.file_path() == Some(path))
    }

    #[must_use]
    pub fn find_by_name(&self, name: &str) -> Option<&Buffer> {
        self.buffers.iter().find(|b| b.name() == name)
    }

    /// The buffer named `name` that visits no file: one that the editor fills itself, such as
    /// `*init-log*`. A buffer that visits a file is never one, even when the file has that name.
    #[must_use]
    pub fn find_unbacked(&self, name: &str) -> Option<&Buffer> {
        self.buffers
            .iter()
            .find(|b| b.name() == name && b.file_path().is_none())
    }

    /// The buffer that the name `name` means to the user. Among buffers with the same name, the
    /// one without a file comes first: a file named like `*init-log*` must not hide the buffer
    /// that the editor fills.
    #[must_use]
    pub fn find_named(&self, name: &str) -> Option<&Buffer> {
        self.find_unbacked(name).or_else(|| self.find_by_name(name))
    }

    /// Adds a buffer with a fresh id, or returns the existing owner of its path (I-23).
    /// Ids are never reused. A copied scratch backing is treated as unbacked (I-26).
    #[must_use]
    pub fn add(self, name: &str, text: Doc, backing: Backing, eol: Eol) -> (Self, BufferId) {
        if let Some(id) = backing
            .path()
            .and_then(|path| self.find_by_path(path))
            .map(Buffer::id)
        {
            return (self, id);
        }
        let backing = if backing.is_scratch() {
            Backing::None
        } else {
            backing
        };
        self.insert(name, text, backing, eol)
    }

    pub(crate) fn add_scratch(self, eol: Eol) -> (Self, BufferId) {
        self.insert(SCRATCH_NAME, Doc::default(), Backing::Scratch {}, eol)
    }

    fn insert(mut self, name: &str, text: Doc, backing: Backing, eol: Eol) -> (Self, BufferId) {
        let id = BufferId(self.next_id);
        self.next_id += 1;
        self.buffers
            .push(Buffer::new(id, name, text, backing).set_eol(eol));
        (self, id)
    }

    /// Updates a buffer in this pool, leaving it unchanged if another buffer owns the new path.
    /// Live editor updates must go through `Editor::with_buffer`.
    ///
    /// # Panics
    /// Panics when `id` is unknown (I-14) or `f` changes the buffer id.
    #[must_use]
    pub fn with_buffer(self, id: BufferId, f: impl FnOnce(Buffer) -> Buffer) -> Self {
        let next = f(self.get_by_id(id).clone());
        self.try_replace(id, next).0
    }

    /// Installs a candidate from a general update, or leaves the pool unchanged on a path conflict.
    pub(crate) fn try_replace(self, id: BufferId, next: Buffer) -> (Self, bool) {
        assert_eq!(next.id, id, "buffer update changed its id");
        if next.file_path() != self.get_by_id(id).file_path()
            && let Some(path) = next.file_path()
            && self.find_by_path(path).is_some()
        {
            return (self, false);
        }
        (self.update_trusted(id, |_| next), true)
    }

    /// Applies a trusted update. Before rebinding, the caller must check that no other buffer
    /// owns the destination path (I-23). Only the existing scratch slot can retain scratch
    /// backing, and only while it is named `*scratch*` (I-26).
    ///
    /// # Panics
    /// Panics when `id` is unknown (I-14) or `f` changes the buffer id.
    #[must_use]
    pub(crate) fn update_trusted(mut self, id: BufferId, f: impl FnOnce(Buffer) -> Buffer) -> Self {
        let i = self.index_of(id);
        let buf = self.buffers.remove(i);
        let was_scratch = buf.backing.is_scratch();
        let mut next = f(buf);
        assert_eq!(next.id, id, "buffer update changed its id");
        if next.backing.is_scratch() && (!was_scratch || next.name != SCRATCH_NAME) {
            next.backing = Backing::None;
        }
        self.buffers.insert(i, next);
        self
    }

    #[must_use]
    pub fn clear_syntax_caches(mut self) -> Self {
        self.buffers = self
            .buffers
            .into_iter()
            .map(Buffer::clear_syntax_cache)
            .collect();
        self
    }

    /// Removes buffer `id`. If `id` was the only buffer, it is replaced by an empty `*scratch*` buffer.
    ///
    /// Returns the new pool and the `BufferId` of the replacement buffer that windows should switch to (I-06).
    ///
    /// # Panics
    /// Panics if `id` is unknown (I-14).
    #[must_use]
    pub fn kill(mut self, id: BufferId, scratch_eol: Eol) -> (Self, BufferId) {
        let index = self.index_of(id);
        self.buffers.remove(index);
        if let Some(first) = self.buffers.first() {
            let replacement = first.id;
            (self, replacement)
        } else {
            self.add_scratch(scratch_eol)
        }
    }
}

impl<'a> IntoIterator for &'a BufferPool {
    type Item = &'a Buffer;
    type IntoIter = core::slice::Iter<'a, Buffer>;

    fn into_iter(self) -> Self::IntoIter {
        self.buffers.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_pool_starts_with_scratch_and_kill_last_recreates_it() {
        let pool = BufferPool::new(Eol::Lf);
        assert_eq!(pool.len(), 1);
        let first = pool.iter().next().unwrap();
        assert_eq!(first.name(), SCRATCH_NAME);
        assert_eq!(first.id(), BufferId(0));
        assert!(first.backing().is_scratch());

        let (pool, replacement) = pool.kill(BufferId(0), Eol::Crlf);
        assert_eq!(pool.len(), 1);
        assert_ne!(replacement, BufferId(0));
        assert_eq!(pool.get_by_id(replacement).name(), SCRATCH_NAME);
        assert!(pool.get_by_id(replacement).backing().is_scratch());
        assert_eq!(pool.get_by_id(replacement).eol(), Eol::Crlf);
    }

    #[test]
    fn buffer_pool_unique_ids() {
        let pool = BufferPool::new(Eol::Lf);
        let (pool, id1) = pool.add("a", Doc::default(), Backing::None, Eol::Lf);
        let (pool, id2) = pool.add("b", Doc::default(), Backing::None, Eol::Lf);
        assert_eq!(id1, BufferId(1));
        assert_eq!(id2, BufferId(2));
        assert_eq!(pool.len(), 3);
    }

    #[test]
    fn scratch_backing_cannot_be_copied_into_another_slot_or_kept_after_renaming() {
        let pool = BufferPool::new(Eol::Lf);
        let scratch = pool.iter().next().unwrap();
        let scratch_id = scratch.id();
        let backing = scratch.backing().clone();
        let (pool, other) = pool.add("other", Doc::default(), backing.clone(), Eol::Lf);
        assert_eq!(pool.get_by_id(other).backing(), &Backing::None);
        let pool = pool.with_buffer(other, |b| b.set_backing(backing));
        assert_eq!(pool.get_by_id(other).backing(), &Backing::None);
        assert!(pool.get_by_id(scratch_id).backing().is_scratch());
        let pool = pool.with_buffer(scratch_id, |b| b.set_name("renamed"));
        assert_eq!(pool.get_by_id(scratch_id).backing(), &Backing::None);
    }

    #[test]
    #[should_panic(expected = "live buffer")]
    fn buffer_pool_kill_unknown_panics() {
        let _ = BufferPool::new(Eol::Lf).kill(BufferId(999), Eol::Lf);
    }
}
