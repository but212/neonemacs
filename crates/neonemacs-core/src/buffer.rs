//! Buffer and `BufferPool` state (§4, §5, §7).
//! Enforces I-08: at least one buffer exists at all times.

use alloc::borrow::ToOwned;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::{ControlFlow, Range};
use weave_tree::{DocError, MAX_SLICE_BYTES};

use crate::eol::Eol;
use crate::file::{Backing, DiskCheckpoint, DiskState};
use crate::syntax::line_state::LineStateScan;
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

// Preserve a small contiguous prefix for cheap nearby seeks and the slice accessor.
const RENDER_SYNTAX_PREFIX_LINES: usize = 4096;
const SYNTAX_LINE_OVERHEAD: usize = 64;
const SYNTAX_LINE_LOOKAHEAD: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SyntaxFrontier {
    next_line: usize,
    state: LexState,
    // A checkpoint can survive pruning even when there is no budget to seek to it yet.
    position: Option<SyntaxLinePosition>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SyntaxLinePosition {
    start: usize,
    pending: Option<(usize, LineStateScan)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SyntaxCache {
    syntax: SyntaxDef,
    line_ends: Vec<LexState>,
    visible_ends: BTreeMap<usize, LexState>,
    frontier: Option<SyntaxFrontier>,
}

impl SyntaxCache {
    fn new(syntax: &SyntaxDef) -> Self {
        Self {
            syntax: syntax.clone(),
            line_ends: Vec::new(),
            visible_ends: BTreeMap::new(),
            frontier: None,
        }
    }

    fn select_frontier_before(&mut self, first_missing: usize) {
        let prefix = self.line_ends.len();
        let (next_line, state) = self
            .visible_ends
            .range(prefix..first_missing)
            .next_back()
            .map_or_else(
                || (prefix, self.line_ends.last().copied().unwrap_or_default()),
                |(&line, &state)| (line + 1, state),
            );
        if !self
            .frontier
            .is_some_and(|f| (next_line..=first_missing).contains(&f.next_line))
        {
            self.frontier = Some(SyntaxFrontier::checkpoint(next_line, state));
        }
    }
}

fn seek_syntax_line(text: &Doc, line: usize, remaining: &mut usize) -> Option<usize> {
    if line != 0 {
        // Tree summaries skip earlier slices; finding the newline can scan one whole slice.
        *remaining = remaining.checked_sub(MAX_SLICE_BYTES)?;
    }
    Some(text.line_to_offset(line).expect("requested line exists"))
}

fn next_syntax_line(text: &Doc, line: usize, start: usize, remaining: &mut usize) -> Option<usize> {
    // The per-line charge covers finding the newline itself, even for an empty line.
    let lookahead = (remaining.checked_sub(SYNTAX_LINE_OVERHEAD)? + 1).min(SYNTAX_LINE_LOOKAHEAD);
    let limit = text.floor_boundary(start.saturating_add(lookahead));
    let mut offset = start;
    let found = text
        .try_for_each_slice(start..limit, |chunk| {
            if let Some(newline) = memchr::memchr(b'\n', chunk) {
                return ControlFlow::Break(offset + newline);
            }
            offset += chunk.len();
            ControlFlow::Continue(())
        })
        .expect("probe is aligned to unit boundaries");
    if let ControlFlow::Break(newline) = found {
        *remaining -= newline - start;
        return Some(newline + 1);
    }
    *remaining -= limit - start;
    // Skip long lines with the index rather than walking their full byte ranges.
    if *remaining < MAX_SLICE_BYTES + SYNTAX_LINE_OVERHEAD {
        return None;
    }
    seek_syntax_line(text, line + 1, remaining)
}

impl SyntaxFrontier {
    const fn checkpoint(next_line: usize, state: LexState) -> Self {
        Self {
            next_line,
            state,
            position: None,
        }
    }

    fn advance(
        &mut self,
        text: &Doc,
        syntax: &SyntaxDef,
        remaining: &mut usize,
    ) -> Option<LexState> {
        let position = match &mut self.position {
            Some(position) => position,
            None => self.position.insert(SyntaxLinePosition {
                start: seek_syntax_line(text, self.next_line, remaining)?,
                pending: None,
            }),
        };
        let start = position.start;
        let (next, state) = if let Some((next, scan)) = &mut position.pending {
            (
                *next,
                scan.advance(text, syntax, start, *next - 1, remaining)?,
            )
        } else {
            let next = next_syntax_line(text, self.next_line, start, remaining)?;
            let range = start..next - 1;
            let cost = syntax
                .tokenization_cost(range.len())
                .max(SYNTAX_LINE_OVERHEAD);
            let state = if cost <= *remaining {
                *remaining -= cost;
                highlight_line_with_state(Some(syntax), text, range, self.state).1
            } else {
                *remaining -= SYNTAX_LINE_OVERHEAD;
                position
                    .pending
                    .insert((next, LineStateScan::new(start, self.state)))
                    .1
                    .advance(text, syntax, start, next - 1, remaining)?
            };
            (next, state)
        };
        *position = SyntaxLinePosition {
            start: next,
            pending: None,
        };
        self.next_line += 1;
        self.state = state;
        Some(state)
    }
}

fn covers_line(ranges: &[Range<usize>], line: usize) -> bool {
    ranges
        .get(ranges.partition_point(|range| range.end <= line))
        .is_some_and(|range| range.start <= line)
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
            Some(previous) => {
                let cache = self.syntax_cache.as_ref().filter(|c| &c.syntax == syntax)?;
                cache
                    .line_ends
                    .get(previous)
                    .or_else(|| cache.visible_ends.get(&previous))
                    .copied()
            }
        }
    }

    /// The contiguous cached prefix for this definition, starting at line zero.
    /// Use `syntax_start_state` to also query states retained for the viewport.
    #[must_use]
    pub fn syntax_line_ends(&self, syntax: &SyntaxDef) -> &[LexState] {
        self.syntax_cache
            .as_ref()
            .filter(|cache| &cache.syntax == syntax)
            .map_or(&[], |cache| cache.line_ends.as_slice())
    }

    fn discard_mismatched_syntax(&mut self, syntax: &SyntaxDef) {
        if self
            .syntax_cache
            .as_ref()
            .is_some_and(|c| &c.syntax != syntax)
        {
            self.syntax_cache = None;
        }
    }

    /// Explicitly fills the contiguous prefix, without the renderer's storage or work limits.
    #[must_use]
    pub fn ensure_syntax_cache(mut self, syntax: &SyntaxDef, through_line: usize) -> Self {
        self.discard_mismatched_syntax(syntax);
        let total_lines = self.text.total_lines();
        let target = through_line.min(total_lines);
        if target == 0 {
            return self;
        }
        let cache = self
            .syntax_cache
            .get_or_insert_with(|| SyntaxCache::new(syntax));
        let start_line = cache.line_ends.len();
        if start_line >= target {
            return self;
        }
        let mut state = cache.line_ends.last().copied().unwrap_or_default();
        let total = self.text.total_bytes();
        let mut start = self.text.line_to_offset(start_line).unwrap_or(total);
        for line in start_line..target {
            let next = self.text.line_to_offset(line + 1).ok();
            let end = next.map_or(total, |offset| offset - 1);
            state = highlight_line_with_state(Some(syntax), &self.text, start..end, state).1;
            cache.line_ends.push(state);
            start = next.unwrap_or(total);
        }
        cache.visible_ends.retain(|&line, _| line >= target);
        self
    }

    /// Select a checkpoint before pruning sparse entries, and scan only through the last miss.
    pub(crate) fn prepare_syntax_viewport(
        mut self,
        syntax: &SyntaxDef,
        ranges: &[Range<usize>],
    ) -> (Self, Option<Range<usize>>) {
        self.discard_mismatched_syntax(syntax);
        let missing = if let Some(cache) = &mut self.syntax_cache {
            let prefix = cache.line_ends.len();
            let mut misses = ranges.iter().flat_map(|range| {
                (range.start.max(prefix)..range.end)
                    .filter(|line| !cache.visible_ends.contains_key(line))
            });
            let missing = misses
                .next()
                .map(|first| first..misses.next_back().unwrap_or(first) + 1);
            if let Some(missing) = &missing {
                cache.select_frontier_before(missing.start);
            }
            cache
                .visible_ends
                .retain(|&line, _| covers_line(ranges, line));
            missing
        } else {
            let mut non_empty = ranges.iter().filter(|range| !range.is_empty());
            non_empty
                .next()
                .map(|first| first.start..non_empty.next_back().unwrap_or(first).end)
        };
        (self, missing)
    }

    pub(crate) fn extend_syntax_viewport(
        mut self,
        syntax: &SyntaxDef,
        ranges: &[Range<usize>],
        missing: Range<usize>,
        mut budget: usize,
    ) -> (Self, usize) {
        let cache = self
            .syntax_cache
            .get_or_insert_with(|| SyntaxCache::new(syntax));
        let mut frontier = cache
            .frontier
            .unwrap_or_else(|| SyntaxFrontier::checkpoint(0, LexState::Normal));
        while frontier.next_line < missing.end {
            let line = frontier.next_line;
            let Some(state) = frontier.advance(&self.text, syntax, &mut budget) else {
                break;
            };
            if line == cache.line_ends.len() && line < RENDER_SYNTAX_PREFIX_LINES {
                cache.line_ends.push(state);
            } else if covers_line(ranges, line) {
                cache.visible_ends.insert(line, state);
            }
        }
        cache.frontier = Some(frontier);
        (self, budget)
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
            if cache
                .visible_ends
                .last_key_value()
                .is_some_and(|(&last, _)| last >= line)
            {
                cache.visible_ends.retain(|&end_line, _| end_line < line);
            }
            if let Some(frontier) = &mut cache.frontier {
                if line < frontier.next_line {
                    cache.frontier = None;
                } else if line == frontier.next_line
                    && let Some(position) = &mut frontier.position
                {
                    position.pending = None;
                }
            }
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
    fn syntax_warming_budgets_forward_probes_and_indexed_seeks() {
        let syntax = SyntaxDef::new(
            "test",
            [String::from("test")].into(),
            Vec::new(),
            None,
            Vec::new(),
            Vec::new(),
            false,
        )
        .with_raw_strings(true);
        for (mut bytes, line, budget, expected) in [
            (
                alloc::vec![b'\n'; MAX_SLICE_BYTES],
                4096,
                4096 * SYNTAX_LINE_OVERHEAD,
                (Some(LexState::Normal), 0),
            ),
            (
                alloc::vec![b'x'; SYNTAX_LINE_LOOKAHEAD],
                1,
                4096,
                (None, 4096 - SYNTAX_LINE_LOOKAHEAD),
            ),
        ] {
            bytes.push(b'\n');
            let b = Buffer::new(
                BufferId(0),
                "notes.test",
                Doc::from_bytes(&bytes),
                Backing::None,
            );
            let range = 0..line;
            let ranges = core::slice::from_ref(&range);
            let (b, missing) = b.prepare_syntax_viewport(&syntax, ranges);
            let (b, remaining) =
                b.extend_syntax_viewport(&syntax, ranges, missing.unwrap(), budget);
            assert_eq!((b.syntax_start_state(&syntax, line), remaining), expected);
            if expected.0.is_none() {
                let (b, missing) = b.prepare_syntax_viewport(&syntax, ranges);
                let (b, remaining) = b.extend_syntax_viewport(
                    &syntax,
                    ranges,
                    missing.unwrap(),
                    MAX_SLICE_BYTES + budget,
                );
                assert_eq!(b.syntax_start_state(&syntax, line), Some(LexState::Normal));
                assert_eq!(remaining, budget - 2 * SYNTAX_LINE_LOOKAHEAD);
            }
        }
    }

    #[test]
    fn syntax_checkpoint_survives_a_pass_with_no_budget() {
        let syntax = SyntaxDef::new(
            "test",
            [String::from("test")].into(),
            Vec::new(),
            None,
            Vec::new(),
            Vec::new(),
            false,
        )
        .with_block_comment("/*", "*/", false)
        .unwrap();
        let near = RENDER_SYNTAX_PREFIX_LINES + 10;
        let far = near + 10;
        let b = Buffer::new(
            BufferId(0),
            "notes.test",
            Doc::from_bytes(&alloc::vec![b'\n'; far + 1]),
            Backing::None,
        )
        .ensure_syntax_cache(&syntax, RENDER_SYNTAX_PREFIX_LINES);
        let ranges = [near..near + 1, far..far + 1];
        let (b, missing) = b.prepare_syntax_viewport(&syntax, &ranges);
        let (b, _) =
            b.extend_syntax_viewport(&syntax, &ranges, missing.unwrap(), MAX_SLICE_BYTES + 2048);
        assert_eq!(
            b.syntax_start_state(&syntax, near + 1),
            Some(LexState::Normal)
        );
        assert_eq!(
            b.syntax_start_state(&syntax, far + 1),
            Some(LexState::Normal)
        );

        let ranges = [near + 1..near + 2, far..far + 1];
        let (b, _) = b.prepare_syntax_viewport(&syntax, &ranges);
        // The scheduler skipped warming this buffer; the old viewport entries are gone.
        assert_eq!(b.syntax_start_state(&syntax, near + 1), None);
        let (b, missing) = b.prepare_syntax_viewport(&syntax, &ranges);
        let (b, _) = b.extend_syntax_viewport(
            &syntax,
            &ranges,
            missing.unwrap(),
            MAX_SLICE_BYTES + SYNTAX_LINE_OVERHEAD,
        );
        assert_eq!(
            b.syntax_start_state(&syntax, near + 2),
            Some(LexState::Normal)
        );
    }

    #[test]
    fn syntax_warming_does_not_spend_budget_past_the_last_missing_end() {
        let syntax = SyntaxDef::new(
            "test",
            [String::from("test")].into(),
            Vec::new(),
            None,
            Vec::new(),
            Vec::new(),
            false,
        )
        .with_block_comment("/*", "*/", false)
        .unwrap();
        let near = RENDER_SYNTAX_PREFIX_LINES;
        let far = near + 8;
        let b = Buffer::new(
            BufferId(0),
            "notes.test",
            Doc::from_bytes(&alloc::vec![b'\n'; far + 1]),
            Backing::None,
        )
        .ensure_syntax_cache(&syntax, near);
        let distant = far..far + 1;
        let (b, missing) = b.prepare_syntax_viewport(&syntax, core::slice::from_ref(&distant));
        let (b, _) = b.extend_syntax_viewport(
            &syntax,
            core::slice::from_ref(&distant),
            missing.unwrap(),
            MAX_SLICE_BYTES + 1024,
        );
        assert_eq!(
            b.syntax_start_state(&syntax, far + 1),
            Some(LexState::Normal)
        );

        let viewports = [near..near + 1, distant];
        let (b, missing) = b.prepare_syntax_viewport(&syntax, &viewports);
        let (b, left) =
            b.extend_syntax_viewport(&syntax, &viewports, missing.unwrap(), MAX_SLICE_BYTES + 128);
        assert_eq!(
            b.syntax_start_state(&syntax, near + 1),
            Some(LexState::Normal)
        );
        assert_eq!(
            b.syntax_start_state(&syntax, far + 1),
            Some(LexState::Normal)
        );
        assert!(left > 0, "the next buffer should still have some budget");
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

    #[test]
    fn prepare_syntax_viewport_ignores_empty_ranges_when_uncached() {
        let def = crate::syntax::SyntaxDef::new(
            "test",
            alloc::vec!["rs".into()],
            alloc::vec![],
            Some("//".into()),
            alloc::vec!["let".into()],
            alloc::vec![],
            false,
        );
        let buf = BufferPool::new(Eol::Lf)
            .get_by_id(BufferId(0))
            .clone()
            .with_text(Doc::from_bytes(b"a\nb\nc\nd\ne\nf\n"));
        let (buf, missing) = buf.prepare_syntax_viewport(&def, core::slice::from_ref(&(5..5)));
        assert_eq!(missing, None);
        let (buf, missing) = buf.prepare_syntax_viewport(&def, &[0..0, 2..4, 5..5]);
        assert_eq!(missing, Some(2..4));
        let _ = buf;
    }
}
