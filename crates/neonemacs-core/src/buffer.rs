//! Buffer and `BufferPool` state (§4, §5, §7).
//! Enforces I-08: at least one buffer exists at all times.

use alloc::borrow::ToOwned;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use weave_tree::DocError;

use crate::eol::Eol;
use crate::file::{Backing, DiskCheckpoint, DiskState};
use crate::syntax::{LexState, SyntaxDef, highlight_line_with_state};
use crate::undo::{Edit, RecordedEdit, UndoLog};
use crate::{Doc, Replace, line_at};

/// The name of the buffer that always exists (I-08, I-42).
pub const SCRATCH_NAME: &str = "*scratch*";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BufferId(pub u32);

/// Identity of the document and EOL used for a write, without retaining the text.
#[derive(Debug, Clone)]
pub struct BufferRevision(Arc<()>, Eol);

impl PartialEq for BufferRevision {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) && self.1 == other.1
    }
}

impl Eq for BufferRevision {}

/// The mark of a buffer. Only an active mark makes a region, which is shown on screen. A text
/// edit, `C-g`, or a copy turns an active mark into an inactive one, which stays for
/// `exchange-point-and-mark` and Lua (I-47).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    Unset,
    Inactive(usize),
    Active(usize),
}

impl Mark {
    const fn pos(self) -> Option<usize> {
        match self {
            Self::Unset => None,
            Self::Inactive(p) | Self::Active(p) => Some(p),
        }
    }

    const fn deactivated(self) -> Self {
        match self {
            Self::Active(p) => Self::Inactive(p),
            other => other,
        }
    }

    fn map(self, f: impl FnOnce(usize) -> usize) -> Self {
        match self {
            Self::Unset => Self::Unset,
            Self::Inactive(p) => Self::Inactive(f(p)),
            Self::Active(p) => Self::Active(f(p)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SyntaxCache {
    syntax: SyntaxDef,
    line_ends: Vec<LexState>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Buffer {
    id: BufferId,
    name: String,
    text: Doc,
    backing: Backing,
    undo: UndoLog,
    modified: bool,
    /// Counts changes of the text that `modified` is measured against (I-41).
    epoch: u32,
    /// Edit and replacement identity (I-38). Pointer identity is used for change detection,
    /// while `Buffer` equality compares the unit payload, not the allocation.
    revision: Arc<()>,
    view_only: bool,
    mark: Mark,
    /// Point when this buffer was last left by its window (anchor, I-01).
    saved_point: usize,
    eol: Eol,
    /// Per-line end-of-line `LexState` cache for multi-line syntax highlighting.
    syntax_cache: Option<SyntaxCache>,
}

impl Buffer {
    #[must_use]
    pub fn new(id: BufferId, name: &str, text: Doc, backing: Backing) -> Self {
        Self {
            id,
            name: name.to_owned(),
            text,
            backing,
            undo: UndoLog::new(),
            modified: false,
            epoch: 0,
            revision: Arc::new(()),
            view_only: false,
            mark: Mark::Unset,
            saved_point: 0,
            eol: Eol::default(),
            syntax_cache: None,
        }
    }

    #[must_use]
    pub const fn id(&self) -> BufferId {
        self.id
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn text(&self) -> &Doc {
        &self.text
    }

    pub(crate) const fn revision(&self) -> &Arc<()> {
        &self.revision
    }

    /// Captures the revision of the same text and EOL the host reads for a write.
    #[must_use]
    pub fn write_revision(&self) -> BufferRevision {
        BufferRevision(Arc::clone(&self.revision), self.eol)
    }

    fn advance_revision(&mut self) {
        // Only a shared revision can be compared against another snapshot. Fork it on mutation
        // without allocating on the unshared editing path.
        let _ = Arc::make_mut(&mut self.revision);
    }

    #[must_use]
    pub const fn backing(&self) -> &Backing {
        &self.backing
    }

    #[must_use]
    pub const fn undo(&self) -> &UndoLog {
        &self.undo
    }

    #[must_use]
    pub const fn modified(&self) -> bool {
        self.modified
    }

    /// The save epoch: it changes whenever the text that `modified` compares against changes (I-41).
    #[must_use]
    pub const fn epoch(&self) -> u32 {
        self.epoch
    }

    #[must_use]
    pub const fn view_only(&self) -> bool {
        self.view_only
    }

    #[must_use]
    pub const fn mark(&self) -> Option<usize> {
        self.mark.pos()
    }

    /// Whether the mark makes a region between it and point (I-47).
    #[must_use]
    pub const fn mark_active(&self) -> bool {
        matches!(self.mark, Mark::Active(_))
    }

    #[must_use]
    pub const fn saved_point(&self) -> usize {
        self.saved_point
    }

    #[must_use]
    pub const fn eol(&self) -> Eol {
        self.eol
    }

    /// Returns the file path if this buffer is backed by a disk file.
    #[must_use]
    pub fn file_path(&self) -> Option<&str> {
        self.backing.path()
    }

    /// Sets `mark`, snapped to a valid unit boundary in `0..=text.total_bytes()` (I-01).
    #[must_use]
    pub fn set_mark(mut self, mark: Option<usize>) -> Self {
        self.mark = match mark {
            Some(m) => Mark::Active(self.text.floor_boundary(m)),
            None => Mark::Unset,
        };
        self
    }

    /// Ends the region and keeps the mark position.
    #[must_use]
    pub const fn deactivate_mark(mut self) -> Self {
        self.mark = self.mark.deactivated();
        self
    }

    /// Sets `saved_point`, snapped to a valid unit boundary in `0..=text.total_bytes()` (I-01).
    #[must_use]
    pub fn set_saved_point(mut self, pos: usize) -> Self {
        self.saved_point = self.text.floor_boundary(pos);
        self
    }

    #[must_use]
    pub const fn set_view_only(mut self, view_only: bool) -> Self {
        self.view_only = view_only;
        self
    }

    #[must_use]
    pub const fn mark_modified(mut self) -> Self {
        self.modified = true;
        self
    }

    #[must_use]
    pub const fn mark_clean(mut self) -> Self {
        self.modified = false;
        self.epoch = self.epoch.wrapping_add(1);
        self
    }

    /// Clears `modified` after an undo returned the text to the one it was measured against.
    /// The epoch stays, since that text did not change (I-41).
    #[must_use]
    pub const fn restore_clean(mut self) -> Self {
        self.modified = false;
        self
    }

    /// Sets the encoding on a detached buffer. Live edits must use `Editor::apply`.
    #[must_use]
    pub const fn set_eol(mut self, eol: Eol) -> Self {
        self.eol = eol;
        self
    }

    /// Start state of `line` for this definition, if cached. Line zero always starts normal.
    #[must_use]
    pub fn syntax_start_state(&self, syntax: &SyntaxDef, line: usize) -> Option<LexState> {
        match line.checked_sub(1) {
            None => Some(LexState::Normal),
            Some(previous) => self.syntax_line_ends(syntax).get(previous).copied(),
        }
    }

    /// Cached end-of-line states for this definition, starting at line zero.
    #[must_use]
    pub fn syntax_line_ends(&self, syntax: &SyntaxDef) -> &[LexState] {
        self.syntax_cache
            .as_ref()
            .filter(|cache| &cache.syntax == syntax)
            .map_or(&[], |cache| cache.line_ends.as_slice())
    }

    #[must_use]
    pub fn ensure_syntax_cache(mut self, syntax: &SyntaxDef, through_line: usize) -> Self {
        let total_lines = self.text.total_lines();
        let target = through_line.min(total_lines);
        if self
            .syntax_cache
            .as_ref()
            .is_some_and(|cache| &cache.syntax != syntax)
        {
            self.syntax_cache = None;
        }
        if target == 0 {
            return self;
        }
        let cache = self.syntax_cache.get_or_insert_with(|| SyntaxCache {
            syntax: syntax.clone(),
            line_ends: Vec::new(),
        });
        let start_line = cache.line_ends.len();
        if start_line >= target {
            return self;
        }
        let mut state = cache.line_ends.last().copied().unwrap_or(LexState::Normal);
        let total = self.text.total_bytes();
        let mut start = self.text.line_to_offset(start_line).unwrap_or(total);
        for line in start_line..target {
            let next = if line + 1 < total_lines {
                self.text.line_to_offset(line + 1).ok()
            } else {
                None
            };
            let end = next.map_or(total, |offset| offset.saturating_sub(1));
            let (_, next_state) =
                highlight_line_with_state(Some(syntax), &self.text, start..end, state);
            cache.line_ends.push(next_state);
            state = next_state;
            start = next.unwrap_or(total);
        }
        self
    }

    #[must_use]
    pub fn clear_syntax_cache(mut self) -> Self {
        self.syntax_cache = None;
        self
    }

    #[must_use]
    pub fn set_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self.syntax_cache = None;
        self
    }

    #[must_use]
    pub fn set_backing(mut self, backing: Backing) -> Self {
        self.backing = backing;
        self
    }

    /// Replaces `text` and snaps `saved_point` and `mark` to valid unit boundaries (I-01).
    /// The undo history described the old text, so it starts over (I-34).
    #[must_use]
    pub fn with_text(mut self, text: Doc) -> Self {
        self.text = text;
        self.undo = UndoLog::new();
        self.epoch = self.epoch.wrapping_add(1);
        self.advance_revision();
        self.saved_point = self.text.floor_boundary(self.saved_point);
        self.mark = self.mark.map(|m| self.text.floor_boundary(m));
        self.syntax_cache = None;
        self
    }

    #[must_use]
    pub fn close_undo(mut self, undo_limit: usize) -> Self {
        self.undo = self.undo.close_with_limit(undo_limit);
        self
    }

    /// Records a completed save with its disk checkpoint (I-05).
    /// To mark a buffer clean without recording a save, use [`Self::mark_clean`].
    ///
    /// ```compile_fail,E0308
    /// use neonemacs_core::{Buffer, DiskState};
    ///
    /// fn record_missing(buffer: Buffer) -> Buffer {
    ///     buffer.record_saved(DiskState::Missing, 1024)
    /// }
    /// ```
    #[must_use]
    pub fn record_saved(mut self, checkpoint: DiskCheckpoint, undo_limit: usize) -> Self {
        if let Backing::File { disk, .. } = &mut self.backing {
            *disk = DiskState::Known(checkpoint);
        }
        self.modified = false;
        self.epoch = self.epoch.wrapping_add(1);
        self.undo = self.undo.close_with_limit(undo_limit);
        self
    }

    /// Installs a clean disk snapshot on a detached buffer, resetting undo history.
    /// [`crate::Editor::with_buffer`] rejects an EOL change from this method. To replace a live
    /// file buffer (including its EOL), pass [`crate::Event::FileRead`] with
    /// [`crate::effect::ReadTarget::Revert`] to [`crate::step`].
    #[must_use]
    pub fn replace_from_disk(mut self, text: Doc, backing: Backing, eol: Eol) -> Self {
        self.backing = backing;
        self.eol = eol;
        self.modified = false;
        self.with_text(text)
    }

    fn apply_text_edit(
        mut self,
        f: impl FnOnce(Doc) -> Result<(Doc, Replace), (Doc, DocError)>,
    ) -> (Self, Option<Edit>) {
        match f(self.text) {
            Ok((next, inv)) => {
                self.text = next;
                (self, Some(Edit::Replace(inv)))
            }
            Err((doc, _err)) => {
                self.text = doc;
                (self, None)
            }
        }
    }

    pub(crate) fn apply_recorded(
        mut self,
        RecordedEdit { edit, span }: RecordedEdit,
        undo_limit: usize,
    ) -> (Self, Option<usize>) {
        let (inverse, edit_offset) = match edit {
            Edit::Replace(r) => {
                let off = r.offset;
                let (next_self, inv) = self.apply_text_edit(|doc| doc.apply(r));
                let Some(inv) = inv else {
                    return (next_self, None);
                };
                self = next_self;
                (inv, Some(off))
            }
            Edit::InsertInline { offset, data } => {
                let (next_self, inv) =
                    self.apply_text_edit(|doc| doc.replace(offset, 0, data.as_slice()));
                let Some(inv) = inv else {
                    return (next_self, None);
                };
                self = next_self;
                (inv, Some(offset))
            }
            Edit::SetEol { from, to } => {
                self.eol = to;
                (Edit::SetEol { from: to, to: from }, None)
            }
        };
        self.advance_revision();
        if let (Some(off), Some(cache)) = (edit_offset, &mut self.syntax_cache) {
            let line = line_at(&self.text, off.min(self.text.total_bytes()));
            cache.line_ends.truncate(line);
        }
        let clean_epoch = (!self.modified).then_some(self.epoch);
        self.modified = true;
        let anchor = |a| self.text.floor_boundary(span.remap(a));
        self.mark = self.mark.deactivated().map(anchor);
        self.saved_point = anchor(self.saved_point);
        let inverse = RecordedEdit {
            edit: inverse,
            span: span.inverse(),
        };
        let (undo, dropped) = self.undo.record(inverse, undo_limit, clean_epoch);
        self.undo = undo;
        (self, Some(dropped))
    }
}

/// A collection of buffers enforcing the invariant that at least one buffer exists (I-08).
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
    /// Panics if `id` is not present in the pool (violating I-08).
    #[must_use]
    pub fn index_of(&self, id: BufferId) -> usize {
        self.buffers
            .iter()
            .position(|b| b.id == id)
            .expect("window refers to a live buffer (I-08)")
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

    /// Adds a buffer with a fresh id, or returns the existing owner of its path (I-37).
    /// Ids are never reused. A copied scratch backing is treated as unbacked (I-42).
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
    /// Panics when `id` is unknown (I-20) or `f` changes the buffer id.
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
    /// owns the destination path (I-37). Only the existing scratch slot can retain scratch
    /// backing, and only while it is named `*scratch*` (I-42).
    ///
    /// # Panics
    /// Panics when `id` is unknown (I-20) or `f` changes the buffer id.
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
    /// Returns the new pool and the `BufferId` of the replacement buffer that windows should switch to (I-08).
    ///
    /// # Panics
    /// Panics if `id` is unknown (I-20).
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
    fn syntax_cache_recomputes_when_definition_changes() {
        let plain = SyntaxDef::new(
            "test",
            [String::from("test")].into(),
            Vec::new(),
            None,
            Vec::new(),
            Vec::new(),
            false,
        );
        let comments = plain.clone().with_block_comment("/*", "*/", false).unwrap();
        let b = Buffer::new(
            BufferId(0),
            "notes.test",
            Doc::from_bytes(b"/*\nlet x"),
            Backing::None,
        );
        let b = b.ensure_syntax_cache(&comments, 1);
        assert!(matches!(
            b.syntax_line_ends(&comments),
            [LexState::BlockComment { .. }]
        ));
        assert!(b.syntax_line_ends(&plain).is_empty());
        let b = b.ensure_syntax_cache(&plain, 1);
        assert_eq!(b.syntax_line_ends(&plain), &[LexState::Normal]);
    }

    #[test]
    fn buffer_pool_starts_with_scratch_and_kill_last_recreates_it() {
        // I-08, I-42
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
