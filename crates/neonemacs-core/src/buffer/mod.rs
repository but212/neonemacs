//! Buffer entity, pool collection, and syntax cache (§4, §5, §7).
//! Enforces I-06: at least one buffer exists at all times.

mod pool;
mod syntax_cache;

pub use pool::BufferPool;

use alloc::borrow::ToOwned;
use alloc::boxed::Box;
use alloc::string::String;
use core::num::NonZeroU64;
use core::ops::Range;
use core::sync::atomic::{AtomicU64, Ordering};
use neonemacs_syntax::{LexState, SyntaxDef};
use syntax_cache::SyntaxCache;
use weave_tree::DocError;

use crate::undo::{EditSpan, RecordedEdit, UndoLog};
use crate::{Backing, DiskCheckpoint, DiskState, Doc, Edit, Eol, Replace, line_at};

/// The name of the buffer that always exists (I-06, I-26).
pub const SCRATCH_NAME: &str = "*scratch*";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BufferId(pub u32);

static NEXT_REVISION_ID: AtomicU64 = AtomicU64::new(1);

fn next_revision_id() -> NonZeroU64 {
    let id = NEXT_REVISION_ID.fetch_add(1, Ordering::Relaxed);
    NonZeroU64::new(id).expect("64-bit revision counter does not wrap")
}

/// Identity of the document and EOL used for a write, without retaining the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferRevision(NonZeroU64);

const _: () = assert!(core::mem::size_of::<BufferRevision>() == 8);

/// The mark of a buffer. Only an active mark makes a region, which is shown on screen. A text
/// edit, `C-g`, or a copy turns an active mark into an inactive one, which stays for
/// `exchange-point-and-mark` and Lua (I-28).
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
pub struct Buffer {
    id: BufferId,
    name: String,
    text: Doc,
    backing: Backing,
    undo: UndoLog,
    modified: bool,
    /// Counts changes of the text that `modified` is measured against (I-02).
    epoch: u32,
    /// Edit and replacement identity (I-24). Compared by `Buffer` equality along with the rest of
    /// the buffer state.
    revision: NonZeroU64,
    view_only: bool,
    mark: Mark,
    /// Point when this buffer was last left by its window (anchor, I-01).
    saved_point: usize,
    eol: Eol,
    /// Per-line end-of-line `LexState` cache for multi-line syntax highlighting.
    syntax_cache: Option<Box<SyntaxCache>>,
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
            revision: next_revision_id(),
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

    pub(crate) const fn revision(&self) -> NonZeroU64 {
        self.revision
    }

    /// Captures the revision of the same text and EOL the host reads for a write.
    #[must_use]
    pub fn write_revision(&self) -> BufferRevision {
        let eol_bit = u64::from(matches!(self.eol, Eol::Crlf));
        let packed = (self.revision.get() << 1) | eol_bit;
        BufferRevision(NonZeroU64::new(packed).expect("shifted non-zero revision is non-zero"))
    }

    fn advance_revision(&mut self) {
        self.revision = next_revision_id();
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
    pub(crate) fn map_undo(mut self, f: impl FnOnce(UndoLog) -> UndoLog) -> Self {
        self.undo = f(self.undo);
        self
    }

    #[must_use]
    pub const fn modified(&self) -> bool {
        self.modified
    }

    /// The save epoch: it changes whenever the text that `modified` compares against changes (I-02).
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

    /// Whether the mark makes a region between it and point (I-28).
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
    /// The epoch stays, since that text did not change (I-02).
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
            Some(previous) => self
                .syntax_cache
                .as_ref()
                .filter(|c| c.matches(syntax))?
                .start_state(previous),
        }
    }

    /// Explicitly fills the contiguous prefix, without the renderer's storage or work limits.
    #[must_use]
    pub fn ensure_syntax_cache(mut self, syntax: &SyntaxDef, through_line: usize) -> Self {
        if self
            .syntax_cache
            .as_ref()
            .is_some_and(|c| !c.matches(syntax))
        {
            self.syntax_cache = None;
        }
        if through_line.min(self.text.total_lines()) == 0 {
            return self;
        }
        self.syntax_cache
            .get_or_insert_with(|| Box::new(SyntaxCache::new(syntax)))
            .ensure_prefix(&self.text, through_line);
        self
    }

    /// Select a checkpoint before pruning sparse entries, and scan only through the last miss.
    pub(crate) fn prepare_syntax_viewport(
        mut self,
        syntax: &SyntaxDef,
        ranges: &[Range<usize>],
    ) -> (Self, Option<Range<usize>>) {
        let missing = SyntaxCache::prepare_viewport(&mut self.syntax_cache, syntax, ranges);
        (self, missing)
    }

    pub(crate) fn extend_syntax_viewport(
        mut self,
        syntax: &SyntaxDef,
        ranges: &[Range<usize>],
        missing: Range<usize>,
        budget: usize,
    ) -> (Self, usize) {
        let remaining = SyntaxCache::extend_viewport(
            &mut self.syntax_cache,
            &self.text,
            syntax,
            ranges,
            missing,
            budget,
        );
        (self, remaining)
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

    /// Replaces `text` and snaps `saved_point` and `mark` to valid unit boundaries (I-01),
    /// recording a reversible replacement in the undo tree.
    #[must_use]
    pub fn with_text(mut self, text: Doc) -> Self {
        let old_len = self.text.total_bytes();
        let new_len = text.total_bytes();
        let old_text = core::mem::replace(&mut self.text, text);
        if old_text != self.text {
            let forward = RecordedEdit::from(Edit::replace(0, old_len, self.text.clone()));
            let inverse = RecordedEdit::from(Edit::replace(0, new_len, old_text));
            let clean_epoch = (!self.modified).then_some(self.epoch);
            let (undo, _) = self
                .undo
                .close_with_limit(0)
                .record(forward, inverse, 0, clean_epoch);
            self.undo = undo.close_with_limit(0);
        }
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

    /// Records a completed save with its disk checkpoint (I-04).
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

    /// Installs a clean disk snapshot on a detached buffer, recording a reversible replacement.
    /// [`crate::Editor::with_buffer`] rejects an EOL change from this method. To replace a live
    /// file buffer (including its EOL), pass [`crate::Event::FileRead`] with
    /// [`crate::effect::ReadTarget::Revert`] to [`crate::step`].
    #[must_use]
    pub fn replace_from_disk(mut self, text: Doc, backing: Backing, eol: Eol) -> Self {
        self.backing = backing;
        self.eol = eol;
        self = self.with_text(text);
        self.modified = false;
        self.epoch = self.epoch.wrapping_add(1);
        self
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

    fn apply_edit_inner(mut self, edit: Edit, span: EditSpan) -> (Self, Option<Edit>) {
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
            cache.invalidate_from(line);
        }
        self.modified = true;
        let anchor = |a| self.text.floor_boundary(span.remap(a));
        self.mark = self.mark.deactivated().map(anchor);
        self.saved_point = anchor(self.saved_point);
        (self, Some(inverse))
    }

    pub(crate) fn apply_replay(self, RecordedEdit { edit, span }: RecordedEdit) -> (Self, bool) {
        let (next, inv) = self.apply_edit_inner(edit, span);
        (next, inv.is_some())
    }

    pub(crate) fn apply_recorded(
        self,
        forward: RecordedEdit,
        undo_limit: usize,
    ) -> (Self, Option<usize>) {
        let clean_epoch = (!self.modified).then_some(self.epoch);
        let span = forward.span;
        let (mut next, inv) = self.apply_edit_inner(forward.edit.clone(), span);
        let Some(inverse) = inv else {
            return (next, None);
        };
        let inverse = RecordedEdit {
            edit: inverse,
            span: span.inverse(),
        };
        let (undo, dropped) = next.undo.record(forward, inverse, undo_limit, clean_epoch);
        next.undo = undo;
        (next, Some(dropped))
    }
}
