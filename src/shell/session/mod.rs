//! Encapsulates the interactive shell session, event loop state, and terminal rendering (I-22, I-24).

mod screen;
#[cfg(test)]
mod tests;

use crate::core::CANCEL_MESSAGE;
use crate::core::effect::{Event as CoreEvent, InitLoad};
use crate::core::step;
use crate::core::{BufferId, Doc, Editor, Eol, Mode};
use crate::shell::recovery::{RecoverySnapshot, RecoveryWorker};
use crate::shell::render::{Cell, RenderScratch};
use crate::shell::startup::{InitSource, configure, init_source};
use crate::shell::terminal::{TerminalGuard, from_terminal};
use crate::shell::{
    BUSY_NOTICE, RUNNING, RecoveryPolicy, ShellOutcome, handle, handle_interactive_with_recovery,
    perform_all_with_recovery,
};
use crossterm::event::{self, Event as TermEvent, KeyEventKind};
use mlua::Lua;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

const DEFAULT_IDLE_BACKUP_DELAY: Duration = Duration::from_secs(5);
const MIN_BACKUP_RETRY_DELAY: Duration = Duration::from_secs(1);

struct TrackedBackup {
    doc: Doc,
    eol: Eol,
    path: String,
    attempt: BackupAttempt,
}

#[derive(Clone, Copy)]
enum BackupAttempt {
    FirstWrite,
    FailedAt(Instant),
    Retry,
}

/// State of an active background shell command.
pub struct ActiveShell {
    pub task: mpsc::Receiver<Result<String, String>>,
    pub(super) tick: usize,
    /// Set when a second command was refused because this one is still running.
    already_running: bool,
    /// The message this command last left in the echo area. Any other message is not its to replace.
    shown: String,
}

impl ActiveShell {
    #[must_use]
    pub fn new(task: mpsc::Receiver<Result<String, String>>) -> Self {
        Self {
            task,
            tick: 0,
            already_running: false,
            shown: RUNNING.to_owned(),
        }
    }

    /// Records that a second command was refused. The refusal left its own message (I-24).
    pub fn set_already_running(&mut self) {
        self.already_running = true;
        self.shown = crate::shell::BUSY_MESSAGE.to_owned();
    }

    /// The command's result, once it has one. A worker that vanished without a result is an error.
    #[must_use]
    pub fn poll(&self) -> Option<Result<String, String>> {
        match self.task.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                Some(Err("Shell command terminated unexpectedly".to_owned()))
            }
        }
    }

    /// Whether the spinner may replace `message`: the echo area is empty, still shows the last
    /// spinner frame, or shows the cancel message that `C-g` leaves.
    #[must_use]
    pub fn owns(&self, message: &str) -> bool {
        message.is_empty() || message == self.shown || message == CANCEL_MESSAGE
    }

    /// The next spinner frame, which becomes the message this command owns.
    pub fn format_status(&mut self) -> String {
        const SPINNER: &[char] = &['|', '/', '-', '\\'];
        self.tick = self.tick.wrapping_add(1);
        let ch = SPINNER[self.tick % SPINNER.len()];
        self.shown = if self.already_running {
            format!("[Running... {ch}] {BUSY_NOTICE}")
        } else {
            format!("[Running... {ch}]")
        };
        self.shown.clone()
    }
}

/// Manages interactive editor state, background tasks, and screen updates.
pub struct ShellSession {
    pub ed: Editor,
    pub lua: Lua,
    active_shell: Option<ActiveShell>,
    curr_cells: Vec<Cell>,
    prev_cells: Vec<Cell>,
    render_scratch: RenderScratch,
    screen_size: (usize, usize),
    #[cfg(unix)]
    pending_suspend: bool,
    recovery_probe: RecoveryPolicy,
    recovery: Option<RecoveryWorker>,
    tracked_backups: BTreeMap<BufferId, TrackedBackup>,
    backup_notice: String,
    last_activity: Instant,
    idle_backup_delay: Duration,
}

pub(super) fn update_editor(slot: &mut Editor, f: impl FnOnce(Editor) -> Editor) {
    let ed = std::mem::take(slot);
    *slot = f(ed);
}

impl ShellSession {
    /// `ed` and `lua` are made together, by `startup::start` or by `lua::bootstrap`.
    #[must_use]
    pub fn new(ed: Editor, lua: Lua) -> Self {
        Self::start(ed, lua, RecoveryPolicy::from_env())
    }

    /// Creates a session using an explicit recovery directory (`None` disables backup and probing).
    #[must_use]
    pub fn with_recovery_dir(ed: Editor, lua: Lua, dir: Option<PathBuf>) -> Self {
        Self::start(
            ed,
            lua,
            dir.map_or(RecoveryPolicy::Disabled, RecoveryPolicy::explicit),
        )
    }

    fn start(mut ed: Editor, lua: Lua, recovery_probe: RecoveryPolicy) -> Self {
        let recovery = match &recovery_probe {
            RecoveryPolicy::Dir {
                path,
                migrate_legacy,
            } => {
                match RecoveryWorker::spawn_in(path.clone(), std::process::id(), *migrate_legacy) {
                    Ok(worker) => Some(worker),
                    Err(error) => {
                        ed = ed.append_message(format!("Crash backups disabled: {error}"));
                        None
                    }
                }
            }
            RecoveryPolicy::Disabled => None,
        };
        Self {
            ed,
            lua,
            active_shell: None,
            curr_cells: Vec::new(),
            prev_cells: Vec::new(),
            render_scratch: RenderScratch::default(),
            screen_size: (0, 0),
            #[cfg(unix)]
            pending_suspend: false,
            recovery_probe,
            recovery,
            tracked_backups: BTreeMap::new(),
            backup_notice: String::new(),
            last_activity: Instant::now(),
            idle_backup_delay: DEFAULT_IDLE_BACKUP_DELAY,
        }
    }

    /// Overrides the idle duration before modified buffers are backed up in the background.
    pub fn set_idle_backup_delay(&mut self, delay: Duration) {
        self.idle_backup_delay = delay;
    }

    /// Builds the settings and the Lua state again from `source`. They replace the current ones
    /// only when `source` applies whole or is absent; the buffers and windows stay (I-54, I-58).
    pub fn reload_init(&mut self, source: InitSource) {
        let lua_slot = &mut self.lua;
        let ed = std::mem::take(&mut self.ed);
        let (ed, load) = match configure(std::path::PathBuf::from(ed.cwd()), source) {
            Ok((fresh, lua, load @ (InitLoad::Applied | InitLoad::Absent))) => {
                *lua_slot = lua;
                (ed.adopt_settings(fresh), load)
            }
            Ok((_, _, load @ (InitLoad::Rejected(_) | InitLoad::Ignored))) => (ed, load),
            Err(e) => (ed, InitLoad::Rejected(e.to_string())),
        };
        let (ed, fx) = step(ed, CoreEvent::InitLoaded(load));
        self.ed = perform_all_with_recovery(ed, Some(&self.lua), fx, &self.recovery_probe);
    }

    const fn should_stop_draining(&self) -> bool {
        #[cfg(unix)]
        {
            self.is_quit() || self.pending_suspend
        }
        #[cfg(not(unix))]
        {
            self.is_quit()
        }
    }

    #[must_use]
    pub const fn is_quit(&self) -> bool {
        self.ed.quit()
    }

    /// Handles a terminal event (e.g. key press).
    pub fn handle_event(&mut self, event: &TermEvent) {
        if let TermEvent::Key(k) = event
            && k.kind == KeyEventKind::Press
            && let Some(key) = from_terminal(k.code, k.modifiers)
        {
            self.last_activity = Instant::now();
            let shell_busy = self.active_shell.is_some();
            let (ed, outcome) = handle_interactive_with_recovery(
                std::mem::take(&mut self.ed),
                Some(&self.lua),
                CoreEvent::Key(key),
                shell_busy,
                &self.recovery_probe,
            );
            self.ed = ed;
            match outcome {
                ShellOutcome::Spawned(task) => {
                    self.active_shell = Some(ActiveShell::new(task));
                }
                ShellOutcome::BusyRejected => {
                    if let Some(active) = &mut self.active_shell {
                        active.set_already_running();
                    }
                }
                ShellOutcome::ReloadInit => self.reload_init(init_source()),
                ShellOutcome::Suspend => self.request_suspend(),
                ShellOutcome::None => {}
            }
            self.sync_clean_and_killed_buffers();
        }
    }

    fn sync_clean_and_killed_buffers(&mut self) {
        self.tracked_backups.retain(|&id, tracked| {
            let live = self.ed.buffers().iter().find(|b| b.id() == id);
            let keep =
                live.is_some_and(|b| b.modified() && b.file_path() == Some(tracked.path.as_str()));
            if !keep && let Some(worker) = &self.recovery {
                worker.enqueue_remove(id, Some(tracked.path.clone()));
            }
            keep
        });
    }

    fn maybe_enqueue_idle_backups(&mut self) {
        if self.last_activity.elapsed() < self.idle_backup_delay {
            return;
        }
        let Some(worker) = &self.recovery else {
            return;
        };
        let retry_delay = self.idle_backup_delay.max(MIN_BACKUP_RETRY_DELAY);
        for buf in self.ed.buffers().iter() {
            if !buf.modified() {
                continue;
            }
            let Some(path) = buf.file_path() else {
                continue;
            };
            let previous = self.tracked_backups.get(&buf.id()).filter(|prev| {
                prev.eol == buf.eol() && prev.path == path && prev.doc == *buf.text()
            });
            let attempt = match previous.map(|prev| prev.attempt) {
                None => BackupAttempt::FirstWrite,
                Some(BackupAttempt::FailedAt(at)) if at.elapsed() >= retry_delay => {
                    BackupAttempt::Retry
                }
                Some(_) => continue,
            };
            let doc = buf.text().clone();
            let eol = buf.eol();
            worker.enqueue_write(RecoverySnapshot {
                buffer_id: buf.id(),
                path: Some(path.to_owned()),
                name: buf.name().to_owned(),
                doc: doc.clone(),
                eol,
            });
            self.tracked_backups.insert(
                buf.id(),
                TrackedBackup {
                    doc,
                    eol,
                    path: path.to_owned(),
                    attempt,
                },
            );
        }
    }

    fn poll_backup_failures(&mut self) {
        let Some(worker) = &self.recovery else { return };
        for failure in worker.take_write_failures() {
            let snap = failure.snapshot;
            let Some(tracked) = self
                .tracked_backups
                .get_mut(&snap.buffer_id)
                .filter(|prev| {
                    snap.path.as_deref() == Some(prev.path.as_str())
                        && prev.eol == snap.eol
                        && prev.doc == snap.doc
                })
            else {
                continue;
            };
            if matches!(tracked.attempt, BackupAttempt::FirstWrite) {
                use std::fmt::Write as _;
                if !self.backup_notice.is_empty() {
                    self.backup_notice.push_str("; ");
                }
                let _ = write!(
                    self.backup_notice,
                    "Cannot back up {}: {}",
                    snap.name, failure.error
                );
            }
            tracked.attempt = BackupAttempt::FailedAt(Instant::now());
        }
    }

    /// Periodic tick (I-24, I-64).
    pub fn tick(&mut self) {
        // 1. Check background shell task (only in Normal mode so active Prompt/Isearch/QueryReplace
        // echo state is never clobbered mid-input; completed output stays buffered in the channel).
        if matches!(self.ed.mode(), Mode::Normal { .. })
            && let Some(active) = &mut self.active_shell
        {
            match active.poll() {
                Some(result) => {
                    let owns_message = active.owns(self.ed.message());
                    self.active_shell = None;
                    let lua = &self.lua;
                    update_editor(&mut self.ed, |ed| {
                        let ed = if owns_message { ed.clear_message() } else { ed };
                        handle(ed, Some(lua), CoreEvent::ShellDone(result))
                    });
                    self.sync_clean_and_killed_buffers();
                }
                None if active.owns(self.ed.message()) => {
                    let status = active.format_status();
                    update_editor(&mut self.ed, |ed| ed.set_message(status));
                }
                None => {}
            }
        }
        self.poll_backup_failures();
        if matches!(self.ed.mode(), Mode::Normal { .. }) && !self.backup_notice.is_empty() {
            let notice = std::mem::take(&mut self.backup_notice);
            update_editor(&mut self.ed, |ed| ed.append_message(notice));
        }
        self.maybe_enqueue_idle_backups();
    }

    fn request_suspend(&mut self) {
        #[cfg(unix)]
        {
            self.pending_suspend = true;
        }
        #[cfg(not(unix))]
        {
            update_editor(&mut self.ed, |ed| {
                ed.set_message("Suspend is only supported on Unix")
            });
        }
    }

    #[cfg(unix)]
    fn suspend(&mut self, guard: &mut TerminalGuard) -> io::Result<()> {
        guard.suspend()?;
        self.prev_cells.clear();
        Ok(())
    }

    pub(super) fn drain_events_with(
        &mut self,
        mut read_ev: impl FnMut() -> io::Result<TermEvent>,
        mut has_more: impl FnMut() -> io::Result<bool>,
    ) -> io::Result<()> {
        loop {
            match read_ev() {
                Ok(ev) => self.handle_event(&ev),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => break,
                Err(e) => return Err(e),
            }
            if self.should_stop_draining() {
                break;
            }
            match has_more() {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => break,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Draws, then handles waiting events and background tasks in a loop (I-22, I-24).
    ///
    /// # Errors
    /// Returns `io::Error` if terminal rendering, event polling, or reading fails.
    pub fn run(
        mut self,
        out: &mut impl Write,
        #[cfg_attr(not(unix), allow(unused_variables))] guard: &mut TerminalGuard,
    ) -> io::Result<()> {
        loop {
            #[cfg(unix)]
            if self.pending_suspend {
                self.pending_suspend = false;
                self.suspend(guard)?;
            }
            self.render(out)?;
            if self.is_quit() {
                if let Some(worker) = self.recovery.take() {
                    worker.drain_and_stop();
                }
                return Ok(());
            }

            self.tick();

            match event::poll(Duration::from_millis(50)) {
                Ok(true) => {
                    self.drain_events_with(event::read, || event::poll(Duration::ZERO))?;
                }
                Ok(false) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }
}
