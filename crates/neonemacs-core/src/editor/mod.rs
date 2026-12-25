//! Editor state.
//!
//! `apply` is the single edit point: it enforces the read-only
//! flag (I-05), records undo (§7), and moves every anchor to a boundary (I-01).
//! Every transition takes the editor by value and returns the new one.

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
mod edit;
mod interaction;
mod kill_ring;

use crate::Doc;
use crate::buffer::{Buffer, BufferId, BufferPool, BufferRevision};
use crate::config::Config;
use crate::effect::{Effect, RecoveredFile, WriteRequest};
use crate::eol::Eol;
use crate::file::{Backing, DiskCheckpoint, DiskState, FilePath};
use crate::keymap::{KeyAliases, Keymap};
use crate::window::{Window, WindowManager};
pub use interaction::{
    Confirm, Direction, Isearch, LastCommand, MatchKind, Mode, Prompt, Purpose, QueryReplace,
    SearchProgress,
};
pub use kill_ring::KillRing;
use neonemacs_syntax::{SyntaxDef, SyntaxRegistry};

#[derive(Debug, Clone)]
enum Echo {
    Notice(String),
    /// Text written by `set_message`, eligible for legacy prompt setup at the next `set_mode`.
    Message(String),
    Prompt(String),
}

impl Echo {
    fn text(&self) -> &str {
        match self {
            Self::Notice(text) | Self::Message(text) | Self::Prompt(text) => text,
        }
    }

    fn into_text(self) -> String {
        match self {
            Self::Notice(text) | Self::Message(text) | Self::Prompt(text) => text,
        }
    }
}

#[derive(Debug, Clone)]
struct Settings {
    config: Config,
    keymap: Keymap,
    key_aliases: KeyAliases,
    syntax_registry: SyntaxRegistry,
    commands: BTreeSet<String>,
    /// Directory that relative file paths resolve against (I-23). Empty until the shell sets it.
    cwd: String,
}

impl Settings {
    fn new(config: Config) -> Self {
        Self {
            config,
            keymap: Keymap::survival(),
            key_aliases: KeyAliases::default(),
            syntax_registry: SyntaxRegistry::new(),
            commands: BTreeSet::new(),
            cwd: String::new(),
        }
    }
}

/// The echo-area message that cancelling (`C-g`, `Esc`) leaves. The shell reads it to tell that nothing
/// else has replaced the spinner.
pub const CANCEL_MESSAGE: &str = "Quit";

#[derive(Debug, Clone)]
struct PendingRecovery {
    id: BufferId,
    recovered: RecoveredFile,
    text: String,
}

#[derive(Debug, Clone)]
pub struct Editor {
    buffers: BufferPool,
    windows: WindowManager,
    // Last buffer to get first use of the shared syntax budget.
    syntax_warm_cursor: Option<BufferId>,
    kill_ring: KillRing,
    mode: Mode,
    /// Kind of the command that just ran. The running command sets it.
    last: LastCommand,
    /// Kind of the command before the running one. Chaining commands read it.
    prev: LastCommand,
    echo: Echo,
    quit: bool,
    settings: Settings,
    pending_recoveries: VecDeque<PendingRecovery>,
    pending_writes: Vec<WriteRequest>,
    // Identifies an in-flight startup candidate independently of document revisions.
    startup_origin: Option<Arc<()>>,
}

impl Default for Editor {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl Editor {
    #[must_use]
    pub fn new(config: Config) -> Self {
        let initial_window = Window {
            buffer: BufferId(0),
            point: 0,
            top: 0,
            left_col: 0,
            height: 0,
        };
        Self {
            buffers: BufferPool::new(config.default_eol()),
            windows: WindowManager::new(initial_window),
            syntax_warm_cursor: None,
            kill_ring: KillRing::new(),
            mode: Mode::normal(),
            last: LastCommand::Other,
            prev: LastCommand::Other,
            echo: Echo::Notice(String::new()),
            quit: false,
            settings: Settings::new(config),
            pending_recoveries: VecDeque::new(),
            pending_writes: Vec::new(),
            startup_origin: None,
        }
    }

    /// Configures a fresh editor, then applies the configured encoding to its clean scratch
    /// if no retained undo entry refers to its EOL. This is initialization, not an edit.
    ///
    /// # Errors
    /// Returns the error from `configure` without publishing an editor.
    pub fn configure_startup<T, E>(
        configure: impl FnOnce(Self) -> Result<(Self, T), E>,
    ) -> Result<(Self, T), E> {
        let origin = Arc::new(());
        let ed = Self {
            startup_origin: Some(Arc::clone(&origin)),
            ..Self::default()
        };
        let (mut ed, result) = configure(ed)?;
        if !ed
            .startup_origin
            .as_ref()
            .is_some_and(|candidate| Arc::ptr_eq(candidate, &origin))
        {
            return Ok((ed, result));
        }
        ed.startup_origin = None;
        let scratch = ed.buffers.iter().find(|b| {
            b.backing().is_scratch() && !b.modified()
                // EOL inverses describe the previous encoding; do not change their baseline.
                && !b.undo().groups().iter().flat_map(crate::undo::Group::edits)
                    .any(crate::undo::UndoEntry::is_set_eol)
        });
        if let Some(id) = scratch.map(Buffer::id) {
            let eol = ed.config().default_eol();
            ed.buffers = ed.buffers.update_trusted(id, |b| b.set_eol(eol));
        }
        Ok((ed, result))
    }

    #[must_use]
    pub fn message(&self) -> &str {
        self.echo.text()
    }

    #[must_use]
    pub fn set_message(mut self, message: impl Into<String>) -> Self {
        self.echo = Echo::Message(message.into());
        self
    }

    /// Adds `note` after the message already shown, joined by `; `. The only place that joins
    /// notices, so none replaces an earlier one (I-35).
    #[must_use]
    pub fn append_message(mut self, note: impl Into<String>) -> Self {
        let note = note.into();
        let mut text = self.echo.into_text();
        if text.is_empty() {
            text = note;
        } else {
            text.push_str("; ");
            text.push_str(&note);
        }
        self.echo = Echo::Notice(text);
        self
    }

    #[must_use]
    pub fn clear_message(mut self) -> Self {
        self.echo = Echo::Notice(String::new());
        self
    }

    #[must_use]
    pub const fn mode(&self) -> &Mode {
        &self.mode
    }

    /// Reapplying the same prompt preserves existing echo ownership.
    /// For compatibility, `set_message` followed by `set_mode` with a different prompt grants
    /// ownership if the message matches its echo. Prefer [`Self::with_prompt`] for prompt setup.
    #[must_use]
    pub fn set_mode(mut self, mode: Mode) -> Self {
        self.echo = match (self.echo, &mode) {
            (echo @ Echo::Prompt(_), _) if self.mode == mode => echo,
            (Echo::Message(text), Mode::Prompt(prompt))
                if self.mode != mode && prompt.matches_echo(&text) =>
            {
                Echo::Prompt(text)
            }
            (echo, _) => Echo::Notice(echo.into_text()),
        };
        self.mode = mode;
        self
    }

    /// The active prompt, only while its input is shown in the echo area (I-28).
    #[must_use]
    pub const fn echoed_prompt(&self) -> Option<&Prompt> {
        match (&self.mode, &self.echo) {
            (Mode::Prompt(prompt), Echo::Prompt(_)) => Some(prompt),
            _ => None,
        }
    }

    /// Installs a prompt and shows its input and cursor in the echo area.
    /// A `notice` temporarily replaces the prompt display without changing its input.
    #[must_use]
    pub fn with_prompt(mut self, prompt: Prompt, notice: Option<String>) -> Self {
        self.echo = match notice {
            Some(text) => Echo::Notice(text),
            None => Echo::Prompt(prompt.echo()),
        };
        self.mode = Mode::Prompt(prompt);
        self
    }

    pub(crate) fn open_prompt(self, label: &str, purpose: Purpose) -> Self {
        self.with_prompt(Prompt::new(label, purpose), None)
    }

    #[must_use]
    pub fn confirm(self, kind: Confirm, message: impl Into<String>) -> Self {
        let text = message.into();
        self.set_mode(Mode::Confirm {
            kind,
            text: text.clone(),
        })
        .set_message(text)
    }

    /// Prompts immediately if not already in `Mode::Confirm`, otherwise queues the recovery prompt.
    #[must_use]
    pub fn enqueue_recovery(
        mut self,
        id: BufferId,
        rec: RecoveredFile,
        message: impl Into<String>,
    ) -> Self {
        let pending = PendingRecovery {
            id,
            recovered: rec,
            text: message.into(),
        };
        if matches!(self.mode, Mode::Confirm { .. }) {
            self.pending_recoveries.push_back(pending);
            self
        } else {
            self.confirm_recovery(pending)
        }
    }

    fn confirm_recovery(self, pending: PendingRecovery) -> Self {
        let PendingRecovery {
            id,
            recovered,
            text,
        } = pending;
        self.confirm(Confirm::RecoverFile { id, recovered }, text)
    }

    /// Advances to the next queued recovery prompt whose buffer still exists, if any.
    #[must_use]
    pub fn next_pending_recovery(mut self) -> Self {
        while let Some(pending) = self.pending_recoveries.pop_front() {
            if self.buffers.iter().any(|b| b.id() == pending.id) {
                return self.confirm_recovery(pending);
            }
        }
        self
    }

    #[must_use]
    pub const fn buffers(&self) -> &BufferPool {
        &self.buffers
    }

    #[must_use]
    pub const fn windows(&self) -> &WindowManager {
        &self.windows
    }

    #[must_use]
    pub fn with_windows(mut self, f: impl FnOnce(WindowManager) -> WindowManager) -> Self {
        self.windows = f(self.windows);
        self
    }

    /// Splits the selected window along `dir`, keeping both panes on the same buffer (I-13).
    #[must_use]
    pub fn split_window(self, dir: crate::window::Dir) -> Self {
        self.with_windows(|wm| wm.split(dir))
    }

    /// Moves focus to the next window in layout order (I-13).
    #[must_use]
    pub fn other_window(self) -> Self {
        self.with_windows(WindowManager::next_window)
    }

    /// Collapses the layout to a single leaf showing the selected window (I-13).
    #[must_use]
    pub fn delete_other_windows(self) -> Self {
        self.with_windows(WindowManager::delete_other_windows)
    }

    /// Sets the selected window's scroll top, snapped to the start of the line holding `pos` (I-01).
    #[must_use]
    pub fn set_window_top(self, pos: usize) -> Self {
        let top = crate::line_start(self.buffer().text(), pos);
        self.with_window(|w| Window { top, ..w })
    }

    #[must_use]
    pub const fn config(&self) -> &Config {
        &self.settings.config
    }

    #[must_use]
    pub fn set_config(mut self, config: Config) -> Self {
        self.settings.config = config;
        self
    }

    /// Sets the directory that relative file paths resolve against (I-23).
    #[must_use]
    pub fn with_cwd(mut self, cwd: String) -> Self {
        self.settings.cwd = cwd;
        self
    }

    #[must_use]
    pub fn cwd(&self) -> &str {
        &self.settings.cwd
    }

    /// Takes the settings of `from` and keeps everything else: buffers, windows, kill ring, and
    /// the interaction state (I-34).
    #[must_use]
    pub fn adopt_settings(mut self, from: Self) -> Self {
        self.settings = from.settings;
        self.buffers = self.buffers.clear_syntax_caches();
        self
    }

    /// The absolute path that `input` names, resolved against the working directory (I-23).
    #[must_use]
    pub fn resolve_path(&self, input: &str) -> FilePath {
        FilePath::resolve(&self.settings.cwd, input)
    }

    #[must_use]
    pub const fn syntax_registry(&self) -> &SyntaxRegistry {
        &self.settings.syntax_registry
    }

    #[must_use]
    pub fn with_syntax_registry(
        mut self,
        f: impl FnOnce(SyntaxRegistry) -> SyntaxRegistry,
    ) -> Self {
        self.settings.syntax_registry = f(self.settings.syntax_registry);
        self.buffers = self.buffers.clear_syntax_caches();
        self
    }

    #[must_use]
    pub const fn commands(&self) -> &BTreeSet<String> {
        &self.settings.commands
    }

    #[must_use]
    pub fn register_command(mut self, name: impl Into<String>) -> Self {
        self.settings.commands.insert(name.into());
        self
    }

    #[must_use]
    pub const fn quit(&self) -> bool {
        self.quit
    }

    #[must_use]
    pub const fn set_quit(mut self, quit: bool) -> Self {
        self.quit = quit;
        self
    }

    #[must_use]
    pub const fn kill_ring(&self) -> &KillRing {
        &self.kill_ring
    }

    #[must_use]
    pub fn with_kill_ring(mut self, f: impl FnOnce(KillRing) -> KillRing) -> Self {
        self.kill_ring = f(self.kill_ring);
        self
    }

    #[must_use]
    pub const fn last(&self) -> LastCommand {
        self.last
    }

    #[must_use]
    pub const fn set_last(mut self, last: LastCommand) -> Self {
        self.last = last;
        self
    }

    #[must_use]
    pub const fn prev(&self) -> LastCommand {
        self.prev
    }

    #[must_use]
    pub const fn keymap(&self) -> &Keymap {
        &self.settings.keymap
    }

    #[must_use]
    pub fn with_keymap(mut self, f: impl FnOnce(Keymap) -> Keymap) -> Self {
        self.settings.keymap = f(self.settings.keymap);
        self
    }

    #[must_use]
    pub const fn key_aliases(&self) -> &KeyAliases {
        &self.settings.key_aliases
    }

    #[must_use]
    pub fn with_key_aliases(mut self, f: impl FnOnce(KeyAliases) -> KeyAliases) -> Self {
        self.settings.key_aliases = f(self.settings.key_aliases);
        self
    }

    #[must_use]
    pub fn window(&self) -> &Window {
        self.windows.current()
    }

    /// Removes buffer `id`. Windows that showed it move to another buffer (I-06).
    /// Killing the last buffer leaves an empty `*scratch*` (A4).
    #[must_use]
    pub fn kill_buffer_id(mut self, id: BufferId) -> Self {
        if self.window().buffer == id {
            self.last = LastCommand::Other;
        }
        let (buffers, replacement) = self.buffers.kill(id, self.settings.config.default_eol());
        self.buffers = buffers;
        let saved = self.buffer_by_id(replacement).saved_point();
        self.windows = self.windows.retarget(id, replacement, saved);
        self
    }

    /// Shows `id` in `index` without changing which window is selected.
    pub(crate) fn show_buffer_in_window(mut self, index: usize, id: BufferId) -> Self {
        let old = *self.windows.layout().leaf(index);
        if old.buffer == id {
            return self;
        }
        self.buffers = self
            .buffers
            .update_trusted(old.buffer, |b| b.set_saved_point(old.point));
        let point = self.buffer_by_id(id).saved_point();
        if index == self.windows.selected() {
            self.last = LastCommand::Other;
        }
        self.set_window(
            index,
            Window {
                buffer: id,
                point,
                top: 0,
                ..old
            },
        )
    }

    /// Shows buffer `id` in the selected window. The old buffer keeps its point.
    #[must_use]
    pub fn switch_to(self, id: BufferId) -> Self {
        let index = self.windows().selected();
        self.show_buffer_in_window(index, id)
    }

    /// Switches to the buffer named `name`, creating an unbacked buffer (or `*scratch*`) if absent (I-06, I-26).
    #[must_use]
    pub(crate) fn switch_to_named(self, name: &str) -> Self {
        if name.is_empty() {
            return self;
        }
        let found = self.buffers().find_named(name).map(Buffer::id);
        if let Some(id) = found {
            self.switch_to(id)
        } else {
            let (ed, id) = if name == crate::buffer::SCRATCH_NAME {
                self.add_scratch()
            } else {
                self.add_buffer(name, Doc::default(), Backing::None)
            };
            ed.switch_to(id)
        }
    }

    /// Replaces the selected window with `f` applied to it (I-13).
    #[must_use]
    pub fn with_window(self, f: impl FnOnce(Window) -> Window) -> Self {
        let w = f(*self.window());
        let index = self.windows.selected();
        self.set_window(index, w)
    }

    fn set_window(mut self, index: usize, w: Window) -> Self {
        let text = self.buffer_by_id(w.buffer).text();
        let w = Window {
            point: text.floor_boundary(w.point),
            top: text.floor_boundary(w.top),
            ..w
        };
        self.windows = self.windows.set_leaf(index, w);
        self
    }

    #[must_use]
    pub fn buffer(&self) -> &Buffer {
        self.buffers.get_by_id(self.window().buffer)
    }

    /// Updates buffer `id`, snapping visiting windows' anchors if the document root changes (I-01).
    /// Changing the selected document's revision clears its command chain even on root reuse (I-24).
    /// Rejects file path conflicts and any EOL change, leaving the buffer unchanged, even if `f`
    /// produces a whole-document replacement with [`Buffer::replace_from_disk`]. Use [`Self::apply`]
    /// for undoable EOL edits or [`Self::replace_buffer_snapshot`] for host-supplied text and EOL.
    /// To install a disk snapshot and its metadata, pass [`crate::Event::FileRead`] with
    /// [`crate::effect::ReadTarget::Revert`] to [`crate::step`].
    /// Panics when `id` is unknown or the update changes it.
    #[must_use]
    pub fn with_buffer(mut self, id: BufferId, f: impl FnOnce(Buffer) -> Buffer) -> Self {
        let old = self.buffers.get_by_id(id);
        let next = f(old.clone());
        assert_eq!(next.id(), id, "buffer update changed its id");
        if old.eol() != next.eol() {
            return self.set_message(
                "Use an EOL edit or replace the whole document to change line endings",
            );
        }
        let root_changed = !old.text().has_same_root(next.text());
        let revision_changed = old.revision() != next.revision();
        let old_groups = old.undo().groups().len();
        let enforce_undo_limit = next.undo().groups().len() > old_groups && !next.undo().is_open();
        let installed;
        (self.buffers, installed) = self.buffers.try_replace(id, next);
        if !installed {
            return self.set_message("Another buffer is visiting that file");
        }
        if enforce_undo_limit {
            let limit = self.settings.config.undo_limit();
            self.buffers = self.buffers.update_trusted(id, |b| b.close_undo(limit));
        }
        if self.window().buffer == id && revision_changed {
            self.selected_document_replaced();
        }
        if root_changed {
            self.snap_window_anchors(id, false)
        } else {
            self
        }
    }

    /// Whether the host still owes a terminal reply for this write request.
    #[must_use]
    pub fn is_write_pending(&self, request: &WriteRequest) -> bool {
        self.pending_writes.contains(request)
    }

    /// Reserves a destination until the host reports success or failure (I-04).
    pub(crate) fn begin_write(mut self, request: WriteRequest) -> (Self, Option<Effect>) {
        if self
            .pending_writes
            .iter()
            .any(|pending| pending.path() == request.path())
        {
            return (
                self.set_message(format!(
                    "Save already in progress for {}",
                    request.path().as_str()
                )),
                None,
            );
        }
        self.pending_writes.push(request.clone());
        (self, Some(Effect::WriteFile(request)))
    }

    /// Releases the destination even if the source was closed or the write failed.
    pub(crate) fn finish_write(
        mut self,
        request: WriteRequest,
        result: Result<(DiskCheckpoint, BufferRevision), String>,
    ) -> Self {
        let Some(index) = self
            .pending_writes
            .iter()
            .position(|pending| pending == &request)
        else {
            return self;
        };
        self.pending_writes.swap_remove(index);
        match result {
            Ok((checkpoint, revision)) => self.record_written(request, checkpoint, revision),
            Err(e) if self.buffers.find_by_id(request.id()).is_some() => {
                self.set_message(format!("Save failed: {e}"))
            }
            Err(_) => self,
        }
    }

    /// Records a successful write only while the source binding still matches the request.
    /// Another buffer owning the destination also prevents reconciliation (I-04, I-23).
    fn record_written(
        mut self,
        request: WriteRequest,
        checkpoint: DiskCheckpoint,
        revision: BufferRevision,
    ) -> Self {
        let id = request.id();
        let path = request.path();
        let Some(buffer) = self.buffers.find_by_id(id) else {
            return self;
        };
        if buffer.backing().resolved_path() != request.source_path() {
            return self.set_message(format!(
                "Wrote {}, but the buffer now visits a different file",
                path.as_str(),
            ));
        }
        if self
            .buffers
            .find_by_path(path.as_str())
            .is_some_and(|b| b.id() != id)
        {
            return self.set_message(format!(
                "Wrote {}, but another buffer now visits it",
                path.as_str()
            ));
        }
        let current = buffer.write_revision() == revision;
        let message = if current {
            format!("Wrote {}", path.as_str())
        } else {
            format!("Wrote {}; current revision not saved", path.as_str())
        };
        let undo_limit = self.config().undo_limit();
        self.buffers = self.buffers.update_trusted(id, |b| {
            let b = if b.backing().resolved_path() == Some(path) {
                b
            } else {
                b.set_name(path.buffer_name()).set_backing(Backing::File {
                    path: path.clone(),
                    disk: DiskState::Known(checkpoint),
                })
            };
            let b = b.record_saved(checkpoint, undo_limit);
            if current { b } else { b.mark_modified() }
        });
        self.set_message(message)
    }

    /// Installs a host-supplied whole document and its EOL, even in a read-only buffer.
    /// Resets undo, snaps window anchors, and resets vertical scroll. Preserves the backing
    /// and read-only flag. A file-backed buffer becomes dirty if its document root or EOL
    /// changes; otherwise the modified flag is preserved. Use [`crate::Event::FileRead`]
    /// to install a disk snapshot and record its baseline.
    ///
    /// # Panics
    /// Panics when `id` is unknown.
    #[must_use]
    pub fn replace_buffer_snapshot(self, id: BufferId, text: Doc, eol: Eol) -> Self {
        self.replace_buffer_text(id, |b| {
            let dirty =
                b.file_path().is_some() && (!b.text().has_same_root(&text) || b.eol() != eol);
            let b = b.with_text(text).set_eol(eol);
            if dirty { b.mark_modified() } else { b }
        })
    }

    /// Replaces the whole text, snaps point, and resets vertical scroll in affected windows.
    /// Invalidates the selected buffer's command chain and active search or query replacement.
    pub(crate) fn replace_buffer_text(
        mut self,
        id: BufferId,
        f: impl FnOnce(Buffer) -> Buffer,
    ) -> Self {
        let limit = self.settings.config.undo_limit();
        self.buffers = self.buffers.update_trusted(id, |b| f(b).close_undo(limit));
        if self.window().buffer == id {
            self.selected_document_replaced();
        }
        self.snap_window_anchors(id, true)
    }

    /// Warms visible buffers under a shared budget, rotating which buffer starts each pass.
    pub(crate) fn warm_syntax_caches(
        mut self,
        requests: BTreeMap<BufferId, (SyntaxDef, Vec<core::ops::Range<usize>>)>,
        mut budget: usize,
    ) -> Self {
        // Requests arrive in BufferId order; the pending subset only needs ordered iteration.
        let mut pending_requests = Vec::new();
        for (id, (def, mut ranges)) in requests {
            ranges.sort_unstable_by_key(|range| range.start);
            ranges.dedup_by(|right, left| {
                if right.start > left.end {
                    return false;
                }
                left.end = left.end.max(right.end);
                true
            });
            let mut missing = None;
            self.buffers = self.buffers.update_trusted(id, |buf| {
                let (buf, first_missing) = buf.prepare_syntax_viewport(&def, &ranges);
                missing = first_missing;
                buf
            });
            if let Some(missing) = missing {
                pending_requests.push((id, def, ranges, missing));
            }
        }
        let start = self.syntax_warm_cursor.map_or(0, |cursor| {
            pending_requests.partition_point(|(id, ..)| *id <= cursor)
        });
        let (before, after) = pending_requests.split_at(start);
        let mut pending = after.iter().chain(before);
        let Some(first) = pending.next() else {
            return self;
        };
        // Remember the first request, not the last: residual work must not reset the rotation.
        self.syntax_warm_cursor = Some(first.0);
        for (id, def, ranges, missing) in core::iter::once(first).chain(pending) {
            if budget == 0 {
                break;
            }
            self.buffers = self.buffers.update_trusted(*id, |buf| {
                let (buf, left) = buf.extend_syntax_viewport(def, ranges, missing.clone(), budget);
                budget = left;
                buf
            });
        }
        self
    }

    /// Like [`Self::with_buffer`], for the buffer of the selected window.
    #[must_use]
    pub fn with_current_buffer(self, f: impl FnOnce(Buffer) -> Buffer) -> Self {
        let id = self.window().buffer;
        self.with_buffer(id, f)
    }

    /// Sets or clears the selected buffer's mark without moving any window (I-01).
    #[must_use]
    pub fn set_mark(mut self, mark: Option<usize>) -> Self {
        let id = self.window().buffer;
        self.buffers = self.buffers.update_trusted(id, |b| b.set_mark(mark));
        self
    }

    #[must_use]
    pub fn set_view_only(mut self, view_only: bool) -> Self {
        let id = self.window().buffer;
        self.buffers = self
            .buffers
            .update_trusted(id, |b| b.set_view_only(view_only));
        self
    }

    pub(crate) fn deactivate_mark(mut self) -> Self {
        let id = self.window().buffer;
        self.buffers = self.buffers.update_trusted(id, Buffer::deactivate_mark);
        self
    }

    fn selected_document_replaced(&mut self) {
        self.clear_command_chain();
        let notice = match self.mode {
            Mode::Isearch(_) => "Search canceled: buffer contents changed",
            Mode::QueryReplace(_) => "Query replace canceled: buffer contents changed",
            _ => return,
        };
        self.mode = Mode::normal();
        self.echo = Echo::Notice(notice.into());
    }

    fn clear_command_chain(&mut self) {
        self.last = LastCommand::Other;
        self.prev = LastCommand::Other;
    }

    fn snap_window_anchors(mut self, id: BufferId, reset_top: bool) -> Self {
        let text = self.buffers.get_by_id(id).text();
        self.windows = self.windows.map_windows(&|w| {
            if w.buffer == id {
                Window {
                    point: text.floor_boundary(w.point),
                    top: if reset_top {
                        0
                    } else {
                        crate::line_start(text, w.top)
                    },
                    ..w
                }
            } else {
                w
            }
        });
        self
    }

    /// Adds a buffer or returns the id of the buffer already visiting its path (I-23).
    #[must_use]
    pub fn add_buffer(self, name: &str, text: Doc, backing: Backing) -> (Self, BufferId) {
        let eol = self.config().default_eol();
        self.add_buffer_with_eol(name, text, backing, eol)
    }

    pub(crate) fn add_buffer_with_eol(
        mut self,
        name: &str,
        text: Doc,
        backing: Backing,
        eol: Eol,
    ) -> (Self, BufferId) {
        let id;
        (self.buffers, id) = self.buffers.add(name, text, backing, eol);
        (self, id)
    }

    pub(crate) fn add_scratch(mut self) -> (Self, BufferId) {
        let (buffers, id) = self.buffers.add_scratch(self.settings.config.default_eol());
        self.buffers = buffers;
        (self, id)
    }

    /// Moves point to `pos`, snapped to a unit boundary (I-01).
    #[must_use]
    pub fn move_point(self, pos: usize) -> Self {
        self.with_window(|w| Window { point: pos, ..w })
    }

    #[must_use]
    pub fn buffer_by_id(&self, id: BufferId) -> &Buffer {
        self.buffers.get_by_id(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::{Key, Prefix};
    use crate::test_support::{editor_with, press, text};
    use crate::window::Dir;
    use crate::{Setting, Value, parse_key_seq};
    use alloc::borrow::ToOwned;

    #[test]
    fn keys_route_through_prefixes() {
        let ed = press(editor_with(""), Key::ctrl('x'));
        assert_eq!(
            ed.mode,
            Mode::Normal {
                prefix: Prefix::with_keys(alloc::vec![Key::ctrl('x')])
            }
        );
        let ed = press(ed, Key::ctrl('g'));
        assert_eq!(
            ed.mode,
            Mode::Normal {
                prefix: Prefix::none()
            }
        );
        assert_eq!(ed.message(), "Quit");
    }

    #[test]
    fn with_buffer_updates_only_target() {
        let (ed, b2) =
            editor_with("first").add_buffer("b2", Doc::from_bytes(b"second"), Backing::None);
        let ed = ed.with_buffer(b2, Buffer::mark_modified);
        assert!(!ed.buffer_by_id(BufferId(0)).modified());
        assert!(ed.buffer_by_id(b2).modified());
    }

    #[test]
    fn generic_update_cannot_publish_an_eol_change() {
        for view_only in [false, true] {
            let ed = editor_with("original").with_current_buffer(|b| b.set_view_only(view_only));
            let original = ed.buffer().clone();
            let ed = ed.with_current_buffer(|b| {
                let eol = b.eol().toggled();
                b.with_text(Doc::from_bytes(b"candidate")).set_eol(eol)
            });
            assert_eq!(ed.buffer(), &original);
        }
    }

    #[test]
    fn startup_cannot_change_a_scratch_from_another_editor() {
        let live = editor_with("a\nb\n");
        let original = live.buffer().clone();
        let config = live
            .config()
            .set(Setting::DefaultEol, Value::Str("crlf".to_owned()))
            .unwrap();
        let (ed, ()) =
            Editor::configure_startup(|_| Ok::<(Editor, ()), ()>((live.set_config(config), ())))
                .unwrap();
        assert_eq!(ed.buffer(), &original);
    }

    #[test]
    fn duplicate_file_paths_reuse_the_owner_and_refuse_rebinding() {
        let ed = editor_with("scratch");
        let original = ed.buffer().clone();
        let backing = Backing::File {
            path: ed.resolve_path("same.txt"),
            disk: crate::DiskState::Unknown,
        };
        let (ed, owner) = ed.add_buffer("owner", Doc::from_bytes(b"file"), backing.clone());
        let (ed, duplicate) = ed.add_buffer("other", Doc::default(), backing.clone());
        assert_eq!(duplicate, owner);
        assert_eq!(ed.buffers().len(), 2);
        let ed = ed.with_current_buffer(|b| b.set_backing(backing).set_name("rebound"));
        assert_eq!(ed.buffer(), &original);
        assert_eq!(ed.buffer_by_id(owner).name(), "owner");
    }

    #[test]
    fn metadata_only_buffer_update_preserves_windows() {
        let ed = editor_with("abcd")
            .with_window(|w| Window {
                point: 3,
                top: 2,
                ..w
            })
            .with_windows(|wm| wm.split(Dir::Below));
        let windows = ed.windows().clone();

        let ed = ed.with_current_buffer(|b| b.set_view_only(true));
        assert!(ed.buffer().view_only());
        assert_eq!(ed.windows(), &windows);
    }

    #[test]
    fn new_buffers_take_the_default_eol() {
        let ed = Editor::new(
            Config::default()
                .set(Setting::DefaultEol, Value::Str("crlf".to_owned()))
                .unwrap(),
        );
        assert_eq!(ed.buffer().eol(), Eol::Crlf);
        let scratch = ed.buffer().id();
        let (ed, id) = ed.add_buffer("n", Doc::default(), Backing::None);
        assert_eq!(ed.buffer_by_id(id).eol(), Eol::Crlf);

        let ed = ed.kill_buffer_id(scratch);
        assert_eq!(ed.buffer().id(), id);
        let (ed, applied) = ed.apply(crate::Edit::SetEol {
            from: Eol::Crlf,
            to: Eol::Lf,
        });
        assert!(applied.is_some());
        assert_eq!(ed.buffer().eol(), Eol::Lf);
        let ed = ed.kill_buffer_id(id);
        assert!(ed.buffer().backing().is_scratch());
        assert_eq!(ed.buffer().eol(), Eol::Crlf);
    }

    #[test]
    fn kill_ring_operations() {
        let kr = KillRing::new();
        assert!(kr.is_empty());
        assert_eq!(kr.len(), 0);
        assert_eq!(kr.last(), None);

        let kr = kr.push(Doc::from_bytes(b"hello"), 120);
        assert_eq!(kr.len(), 1);
        assert_eq!(kr.last(), Some(&Doc::from_bytes(b"hello")));

        let kr = kr.append_last(Doc::from_bytes(b" world"));
        assert_eq!(kr.len(), 1);
        assert_eq!(kr.last(), Some(&Doc::from_bytes(b"hello world")));

        let kr = kr.push(Doc::from_bytes(b"second"), 120);
        assert_eq!(kr.len(), 2);
        assert_eq!(kr.last(), Some(&Doc::from_bytes(b"second")));

        let kr = kr.rotate_right(1);
        assert_eq!(kr.last(), Some(&Doc::from_bytes(b"hello world")));
    }

    #[test]
    fn editor_encapsulation_and_transitions() {
        let ed = Editor::new(Config::default());
        assert_eq!(ed.message(), "");
        assert!(!ed.quit());

        let ed = ed.set_message("status");
        assert_eq!(ed.message(), "status");
        let ed = ed.clear_message();
        assert_eq!(ed.message(), "");

        let ed = ed.set_quit(true);
        assert!(ed.quit());

        let ed = ed.with_kill_ring(|kr| kr.push(Doc::from_bytes(b"sample"), 120));
        assert_eq!(ed.kill_ring().last(), Some(&Doc::from_bytes(b"sample")));

        let ed = ed.with_keymap(|km| km.bind_str("C-x 2", "split-window-below").unwrap());
        let key = parse_key_seq("C-x 2").unwrap();
        assert_eq!(ed.keymap().lookup(&key), Some("split-window-below"));
    }

    #[test]
    fn append_message_joins_notices_in_order() {
        // I-35
        let ed = Editor::new(Config::default()).append_message("first");
        assert_eq!(ed.message(), "first");
        let ed = ed.append_message("second").append_message("third");
        assert_eq!(ed.message(), "first; second; third");
    }

    #[test]
    fn adopt_settings_moves_settings_and_keeps_documents() {
        // I-34
        let ed = editor_with("kept").set_message("kept message");
        let from = Editor::new(
            Config::default()
                .set(Setting::FillColumn, Value::Int(85))
                .unwrap(),
        )
        .with_cwd("elsewhere".to_owned())
        .with_keymap(|km| km.bind_str("C-x 9", "forward-char").unwrap())
        .with_current_buffer(|b| b.with_text(Doc::from_bytes(b"dropped")));
        let ed = ed.adopt_settings(from);
        assert_eq!(ed.config().fill_column(), 85);
        assert_eq!(ed.cwd(), "elsewhere");
        let key = parse_key_seq("C-x 9").unwrap();
        assert_eq!(ed.keymap().lookup(&key), Some("forward-char"));
        assert_eq!(text(&ed), "kept");
        assert_eq!(ed.message(), "kept message");
    }

    #[test]
    fn replacing_text_snaps_only_windows_visiting_that_buffer() {
        let ed = editor_with("abcdef").with_window(|w| Window {
            point: 5,
            top: 2,
            ..w
        });
        let id = ed.window().buffer;
        let (ed, other) = ed.add_buffer("other", Doc::from_bytes(b"unrelated"), Backing::None);
        let ed = ed
            .with_windows(|wm| wm.split(Dir::Below))
            .with_window(|w| Window { point: 4, ..w })
            .with_windows(|wm| wm.next_window().split(Dir::Right).next_window());
        let ed = ed.show_buffer_in_window(2, other).move_point(6);
        let unrelated = *ed.window();

        let ed = ed.with_buffer(id, |b| b.with_text(Doc::from_bytes("가".as_bytes())));
        for index in [0, 1] {
            let w = ed.windows().layout().leaf(index);
            assert_eq!((w.buffer, w.point, w.top), (id, 3, 0));
        }
        assert_eq!(*ed.window(), unrelated);
    }

    #[test]
    fn syntax_registry_update_and_adopt_settings_invalidate_buffer_syntax_cache() {
        use crate::render;
        use alloc::vec;
        use alloc::vec::Vec;
        use neonemacs_syntax::{LexState, SyntaxDef};

        let c_style = SyntaxDef::new(
            "demo",
            vec!["demo".to_owned()],
            Vec::new(),
            None,
            Vec::new(),
            Vec::new(),
            false,
        )
        .with_block_comment("/*", "*/", false)
        .unwrap();
        let pascal_style = SyntaxDef::new(
            "demo",
            vec!["demo".to_owned()],
            Vec::new(),
            None,
            Vec::new(),
            Vec::new(),
            false,
        )
        .with_block_comment("(*", "*)", false)
        .unwrap();

        let ed = Editor::new(Config::default())
            .with_syntax_registry(|reg| reg.register(c_style.clone()))
            .with_current_buffer(|b| {
                b.set_name("test.demo")
                    .with_text(Doc::from_bytes(b"/* open\nx"))
            });
        let ed = render::scroll_with_areas(ed, 20, 6).0;
        let block = LexState::BlockComment {
            rule: 0,
            depth: core::num::NonZeroU32::MIN,
        };
        assert_eq!(ed.buffer().syntax_start_state(&c_style, 1), Some(block));

        // Replacing syntax definition via with_syntax_registry clears cached LexState.
        let ed = ed.with_syntax_registry(|reg| reg.register(pascal_style.clone()));
        assert_eq!(ed.buffer().syntax_start_state(&c_style, 1), None);
        let ed = render::scroll_with_areas(ed, 20, 6).0;
        assert_eq!(
            ed.buffer().syntax_start_state(&pascal_style, 1),
            Some(LexState::Normal)
        );

        // Replacing settings via adopt_settings also clears cached LexState.
        let fresh = Editor::new(Config::default())
            .with_syntax_registry(|reg| reg.register(c_style.clone()));
        let ed = ed.adopt_settings(fresh);
        assert_eq!(ed.buffer().syntax_start_state(&pascal_style, 1), None);
        let ed = render::scroll_with_areas(ed, 20, 6).0;
        assert_eq!(ed.buffer().syntax_start_state(&c_style, 1), Some(block));
    }
}
