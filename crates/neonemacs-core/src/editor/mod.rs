//! Editor state.
//!
//! `apply` is the single edit point: it enforces the read-only
//! flag (I-06), records undo (§7), and moves every anchor to a boundary (I-01).
//! Every transition takes the editor by value and returns the new one.

use alloc::collections::{BTreeSet, VecDeque};
use alloc::string::String;
use alloc::sync::Arc;
mod edit;
mod interaction;
mod kill_ring;

use crate::Doc;
use crate::buffer::BufferPool;
use crate::config::Config;
use crate::effect::RecoveredFile;
use crate::file::{Backing, FilePath};
use crate::keymap::{KeyAliases, Keymap};
use crate::syntax::{SyntaxDef, SyntaxRegistry};
use crate::window::WindowManager;
pub use interaction::{
    Confirm, Direction, Isearch, LastCommand, MatchKind, Mode, Prefix, Prompt, Purpose,
    QueryReplace, SearchProgress,
};
pub use kill_ring::KillRing;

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
    /// Directory that relative file paths resolve against (I-37). Empty until the shell sets it.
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

pub use crate::buffer::{Buffer, BufferId};
pub use crate::window::{Dir, Layout, Window};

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
            kill_ring: KillRing::new(),
            mode: Mode::normal(),
            last: LastCommand::Other,
            prev: LastCommand::Other,
            echo: Echo::Notice(String::new()),
            quit: false,
            settings: Settings::new(config),
            pending_recoveries: VecDeque::new(),
        }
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
    /// notices, so none replaces an earlier one (I-56).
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

    /// The active prompt, only while its input is shown in the echo area (I-47).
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

    #[must_use]
    pub const fn config(&self) -> &Config {
        &self.settings.config
    }

    #[must_use]
    pub fn set_config(mut self, config: Config) -> Self {
        self.settings.config = config;
        self
    }

    /// Sets the directory that relative file paths resolve against (I-37).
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
    /// the interaction state (I-58).
    #[must_use]
    pub fn adopt_settings(mut self, from: Self) -> Self {
        self.settings = from.settings;
        self.buffers = self.buffers.clear_syntax_caches();
        self
    }

    /// The absolute path that `input` names, resolved against the working directory (I-37).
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

    /// Removes buffer `id`. Windows that showed it move to another buffer (I-08).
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
        self = self.with_buffer(old.buffer, |b| b.set_saved_point(old.point));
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

    /// Replaces the selected window with `f` applied to it (I-19).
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
    /// Changing the selected document's revision clears its command chain even on root reuse (I-38).
    /// Panics when `id` is unknown (I-20).
    #[must_use]
    pub fn with_buffer(mut self, id: BufferId, f: impl FnOnce(Buffer) -> Buffer) -> Self {
        let mut root_changed = false;
        let mut revision_changed = false;
        let mut old_groups = 0;
        self.buffers = self.buffers.with_buffer(id, |buffer| {
            let old_text = buffer.text().clone();
            let old_revision = Arc::clone(buffer.revision());
            old_groups = buffer.undo().groups().len();
            let buffer = f(buffer);
            root_changed = !old_text.has_same_root(buffer.text());
            revision_changed = !Arc::ptr_eq(&old_revision, buffer.revision());
            buffer
        });
        if self.window().buffer == id {
            let groups = self.buffer().undo().groups().len();
            if revision_changed {
                self.selected_document_replaced();
            } else if groups < old_groups {
                self.rebase_undo_chain(old_groups - groups, groups);
            } else if groups > old_groups {
                // Installing an untrimmed snapshot must not resurrect an older chain.
                self.clear_undo_chain();
            }
        }
        if root_changed {
            self.snap_window_anchors(id, false)
        } else {
            self
        }
    }

    /// Replaces the whole text, snaps point, and resets vertical scroll in affected windows.
    /// Invalidates the selected buffer's command chain and active search or query replacement.
    pub(crate) fn replace_buffer_text(
        mut self,
        id: BufferId,
        f: impl FnOnce(Buffer) -> Buffer,
    ) -> Self {
        self.buffers = self.buffers.with_buffer(id, f);
        if self.window().buffer == id {
            self.selected_document_replaced();
        }
        self.snap_window_anchors(id, true)
    }

    /// Warms the syntax cache without changing text or revisiting window anchors.
    pub(crate) fn ensure_syntax_cache(
        mut self,
        id: BufferId,
        def: &SyntaxDef,
        through: usize,
    ) -> Self {
        self.buffers = self
            .buffers
            .with_buffer(id, |b| b.ensure_syntax_cache(def, through));
        self
    }

    /// Like `with_buffer`, for the buffer of the selected window.
    #[must_use]
    pub fn with_current_buffer(self, f: impl FnOnce(Buffer) -> Buffer) -> Self {
        let id = self.window().buffer;
        self.with_buffer(id, f)
    }

    /// Sets or clears the selected buffer's mark without moving any window (I-01).
    #[must_use]
    pub fn set_mark(mut self, mark: Option<usize>) -> Self {
        let id = self.window().buffer;
        self.buffers = self.buffers.with_buffer(id, |b| b.set_mark(mark));
        self
    }

    pub(crate) fn deactivate_mark(mut self) -> Self {
        let id = self.window().buffer;
        self.buffers = self.buffers.with_buffer(id, Buffer::deactivate_mark);
        self
    }

    /// Snaps `point` and resets `top` for every window displaying buffer `id` (I-01).
    #[must_use]
    pub fn snap_windows_for_buffer(mut self, id: BufferId) -> Self {
        if self.window().buffer == id {
            self.clear_command_chain();
        }
        self.snap_window_anchors(id, true)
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

    /// Adds a buffer and returns its id. Ids are never reused.
    #[must_use]
    pub fn add_buffer(mut self, name: &str, text: Doc, backing: Backing) -> (Self, BufferId) {
        let eol = self.settings.config.default_eol();
        let (buffers, id) = self.buffers.add(name, text, backing, eol);
        self.buffers = buffers;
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
    use crate::keymap::Key;
    use crate::test_support::{editor_with, press, text};
    use crate::{Eol, Setting, Value, parse_key_seq};
    use alloc::borrow::ToOwned;

    #[test]
    fn keys_route_through_prefixes() {
        let ed = press(editor_with(""), Key::ctrl('x'));
        assert_eq!(
            ed.mode,
            Mode::Normal {
                prefix: Prefix::CtlX
            }
        );
        let ed = press(ed, Key::ctrl('g'));
        assert_eq!(
            ed.mode,
            Mode::Normal {
                prefix: Prefix::None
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

        let ed = ed
            .with_buffer(id, |b| b.set_eol(Eol::Lf))
            .kill_buffer_id(scratch);
        assert_eq!(ed.buffer().id(), id);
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
        // I-56
        let ed = Editor::new(Config::default()).append_message("first");
        assert_eq!(ed.message(), "first");
        let ed = ed.append_message("second").append_message("third");
        assert_eq!(ed.message(), "first; second; third");
    }

    #[test]
    fn adopt_settings_moves_settings_and_keeps_documents() {
        // I-58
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
    fn with_windows_and_snap_windows_for_buffer() {
        let ed = Editor::new(Config::default())
            .with_current_buffer(|b| b.with_text(Doc::from_bytes("가나다라".as_bytes())))
            .with_window(|w| Window {
                point: 9,
                top: 6,
                ..w
            })
            .with_windows(|wm| wm.split(Dir::Below));
        let id = ed.window().buffer;
        let ed = ed
            .with_buffer(id, |b| b.with_text(Doc::from_bytes("가".as_bytes())))
            .snap_windows_for_buffer(id);
        assert_eq!(ed.window().point, 3);
        assert_eq!(ed.window().top, 0);
    }

    #[test]
    fn syntax_registry_update_and_adopt_settings_invalidate_buffer_syntax_cache() {
        use crate::render;
        use crate::syntax::{LexState, SyntaxDef};
        use alloc::vec;
        use alloc::vec::Vec;
        use core::num::NonZeroUsize;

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
        assert_eq!(
            ed.buffer().syntax_start_state(1),
            Some(LexState::BlockComment {
                depth: NonZeroUsize::MIN
            })
        );

        // Replacing syntax definition via with_syntax_registry clears cached LexState.
        let ed = ed.with_syntax_registry(|reg| reg.register(pascal_style));
        let ed = render::scroll_with_areas(ed, 20, 6).0;
        assert_eq!(ed.buffer().syntax_start_state(1), Some(LexState::Normal));

        // Replacing settings via adopt_settings also clears cached LexState.
        let fresh =
            Editor::new(Config::default()).with_syntax_registry(|reg| reg.register(c_style));
        let ed = ed.adopt_settings(fresh);
        let ed = render::scroll_with_areas(ed, 20, 6).0;
        assert_eq!(
            ed.buffer().syntax_start_state(1),
            Some(LexState::BlockComment {
                depth: NonZeroUsize::MIN
            })
        );
    }
}
