//! Performs effects. The only module that touches the file system, processes, and Lua. The terminal
//! input conversion is in `terminal`.
//!
//! The core returns effects, and this module performs them in order. Each one yields one event,
//! which goes back to the core. A Lua command runs inside the event that started it: the `run`
//! function in Lua calls back into the core synchronously, with no `RefCell` borrow held (I-21).

pub mod file;
pub mod lua;
pub mod recovery;
pub mod registore;
pub mod render;
pub mod session;
pub mod startup;
pub mod terminal;

use crate::core::Editor;
use crate::core::ShellSpec;
use crate::core::effect::{Effect, Effects, Event};
use crate::core::step;
use mlua::Lua;
use std::cell::RefCell;
use std::env;
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc;
use std::thread;

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

pub(crate) fn xdg_path(
    xdg: Option<&OsStr>,
    home: Option<&Path>,
    fallback: &[&str],
    file: &str,
) -> Option<PathBuf> {
    let base = xdg.filter(|s| !s.is_empty()).map_or_else(
        || {
            home.map(|h| {
                let mut p = h.to_path_buf();
                p.extend(fallback);
                p
            })
        },
        |xdg| Some(PathBuf::from(xdg)),
    )?;
    Some(base.join("neonemacs").join(file))
}

pub(crate) fn xdg_env_path(env_var: &str, fallback: &[&str], file: &str) -> Option<PathBuf> {
    let xdg = env::var_os(env_var);
    let home = home_dir();
    xdg_path(xdg.as_deref(), home.as_deref(), fallback, file)
}

/// The echo-area message while a background shell command runs, before the spinner's first frame.
pub const RUNNING: &str = "[Running...]";

/// What a refused second command adds to the running message.
pub const BUSY_NOTICE: &str = "A shell command is already running";

/// Full message shown when a second shell command is refused while one is already running.
pub const BUSY_MESSAGE: &str = "[Running...] A shell command is already running";

/// The result of an interactive shell command dispatch.
#[derive(Debug)]
pub enum ShellOutcome {
    None,
    Spawned(mpsc::Receiver<Result<String, String>>),
    BusyRejected,
    /// The caller must reload `init.lua`: only it can replace the Lua state.
    ReloadInit,
    /// The caller must suspend the terminal session (`SIGTSTP` on Unix).
    Suspend,
}

/// Runs `command` in a background thread without blocking the editor UI (I-24).
#[must_use]
pub fn spawn_shell(command: String, shell: ShellSpec) -> mpsc::Receiver<Result<String, String>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let res = run_shell_capped(&command, &shell, MAX_SHELL_OUTPUT);
        let _ = tx.send(res);
    });
    rx
}

/// Directory policy shared by backup writes and recovery probes.
#[derive(Clone, Debug, Default)]
pub enum RecoveryPolicy {
    Dir {
        path: PathBuf,
        migrate_legacy: bool,
    },
    #[default]
    Disabled,
}

impl RecoveryPolicy {
    pub(crate) fn from_env() -> Self {
        recovery::recovery_dir().map_or(Self::Disabled, |path| Self::Dir {
            path,
            migrate_legacy: true,
        })
    }

    /// Creates a policy targeting `path` without migrating legacy recovery files.
    #[must_use]
    pub fn explicit(path: PathBuf) -> Self {
        Self::Dir {
            path,
            migrate_legacy: false,
        }
    }
}

/// Configuration for starting a [`session::ShellSession`].
#[derive(Clone, Debug)]
pub struct SessionConfig {
    pub recovery: RecoveryPolicy,
    pub idle_backup_delay: std::time::Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            recovery: RecoveryPolicy::Disabled,
            idle_backup_delay: session::DEFAULT_IDLE_BACKUP_DELAY,
        }
    }
}

/// Applies `event` in an interactive session using `probe` for `Effect::ProbeRecovery`.
///
/// Spawns `RunShell` in the background (I-24) while performing other effects immediately. If
/// `shell_busy` is true, rejects new shell commands.
/// `ReloadInit` is handed back to the caller, since the Lua state is borrowed here.
#[must_use]
pub fn handle_interactive(
    ed: Editor,
    lua: Option<&Lua>,
    event: Event,
    shell_busy: bool,
    probe: &RecoveryPolicy,
) -> (Editor, ShellOutcome) {
    let (ed, effects) = step(ed, event);
    let mut outcome = ShellOutcome::None;
    let mut sync_effects = Vec::new();
    for effect in effects {
        if matches!(
            effect,
            Effect::RunShell { .. } | Effect::ReloadInit | Effect::Suspend
        ) {
            debug_assert!(
                matches!(outcome, ShellOutcome::None),
                "one step yields at most one RunShell, ReloadInit, or Suspend (I-15)"
            );
        }
        match effect {
            Effect::RunShell { .. } if shell_busy => outcome = ShellOutcome::BusyRejected,
            Effect::RunShell { command, shell } => {
                outcome = ShellOutcome::Spawned(spawn_shell(command, shell));
            }
            Effect::ReloadInit => outcome = ShellOutcome::ReloadInit,
            Effect::Suspend => outcome = ShellOutcome::Suspend,
            effect => sync_effects.push(effect),
        }
    }
    let ed = perform_all(ed, lua, sync_effects, probe);
    let ed = match &outcome {
        ShellOutcome::Spawned(_) => ed.set_message(RUNNING),
        ShellOutcome::BusyRejected => ed.set_message(BUSY_MESSAGE),
        ShellOutcome::None | ShellOutcome::ReloadInit | ShellOutcome::Suspend => ed,
    };
    (ed, outcome)
}

/// Explicit state machine for the shell's borrowed `Editor` slot (I-21).
pub(crate) enum EditorSlot {
    Ready(Box<Editor>),
    InUse,
    Poisoned,
}

impl EditorSlot {
    #[must_use]
    pub(crate) fn new(ed: Editor) -> Self {
        Self::Ready(Box::new(ed))
    }

    pub(crate) fn take(&mut self) -> Editor {
        match std::mem::replace(self, Self::InUse) {
            Self::Ready(ed) => *ed,
            Self::InUse => panic!("editor is not in the cell (re-entrant borrow, I-21)"),
            Self::Poisoned => panic!("editor slot poisoned by prior panic"),
        }
    }

    pub(crate) fn as_ref(&self) -> &Editor {
        match self {
            Self::Ready(ed) => ed,
            Self::InUse => panic!("editor is not in the cell (I-21)"),
            Self::Poisoned => panic!("editor slot poisoned by prior panic"),
        }
    }

    pub(crate) fn into_editor(self) -> Editor {
        match self {
            Self::Ready(ed) => *ed,
            Self::InUse => panic!("editor is not in the cell (I-21)"),
            Self::Poisoned => panic!("editor slot poisoned by prior panic"),
        }
    }
}

/// Performs `effects` in order with an explicit recovery probe policy.
#[must_use]
pub fn perform_all(
    ed: Editor,
    lua: Option<&Lua>,
    effects: Effects,
    probe: &RecoveryPolicy,
) -> Editor {
    if effects.is_empty() {
        return ed;
    }
    with_owned_editor(ed, |cell| perform_effects(cell, lua, effects, probe)).0
}

fn with_owned_editor<R>(
    ed: Editor,
    run: impl FnOnce(&Rc<RefCell<EditorSlot>>) -> R,
) -> (Editor, R) {
    let cell = Rc::new(RefCell::new(EditorSlot::new(ed)));
    let result = run(&cell);
    let ed = Rc::try_unwrap(cell)
        .unwrap_or_else(|_| panic!("editor cell still borrowed after Lua call"))
        .into_inner()
        .into_editor();
    (ed, result)
}

/// Runs `f` against the editor in `cell`, putting the returned editor back. The cell is `InUse`
/// only during this call (I-21), and transitions to `Poisoned` if `f` unwinds.
///
/// # Panics
/// Panics if `cell` is `InUse` (violating I-21) or `Poisoned` from a prior panic.
pub(crate) fn with_editor_cell<R>(
    cell: &RefCell<EditorSlot>,
    f: impl FnOnce(Editor) -> (Editor, R),
) -> R {
    struct PoisonGuard<'a> {
        cell: &'a RefCell<EditorSlot>,
        restored: bool,
    }

    impl Drop for PoisonGuard<'_> {
        fn drop(&mut self) {
            if !self.restored {
                *self.cell.borrow_mut() = EditorSlot::Poisoned;
            }
        }
    }

    let ed = cell.borrow_mut().take();
    let mut guard = PoisonGuard {
        cell,
        restored: false,
    };
    let (ed, out) = f(ed);
    *cell.borrow_mut() = EditorSlot::Ready(Box::new(ed));
    guard.restored = true;
    out
}

/// Performs `effects` against the editor in `cell`. Each event goes back to the core.
/// No `RefCell` borrow is held while an effect runs (I-21).
fn perform_effects(
    cell: &Rc<RefCell<EditorSlot>>,
    lua: Option<&Lua>,
    effects: Effects,
    probe: &RecoveryPolicy,
) {
    for effect in effects {
        if let Some(event) = perform(cell, effect, lua, probe) {
            let next = with_editor_cell(cell, |ed| step(ed, event));
            perform_effects(cell, lua, next, probe);
        }
    }
}

/// Runs Lua source with the API bound to `ed`. Commands that `run` performs take effect as they do from a key.
/// `name` is the chunk name that error messages show: `=init.lua` reads as `init.lua:<line>:` (I-55).
pub(crate) fn run_source(
    ed: Editor,
    lua: &Lua,
    name: &str,
    source: &str,
    probe: &RecoveryPolicy,
) -> (Editor, mlua::Result<()>) {
    with_owned_editor(ed, |cell| {
        lua::with_api(lua, Rc::clone(cell), probe.clone(), |lua| {
            lua.load(source).set_name(name).exec()
        })
    })
}

/// Performs one effect and returns the event that answers it, if any.
fn perform(
    cell: &Rc<RefCell<EditorSlot>>,
    effect: Effect,
    lua: Option<&Lua>,
    probe: &RecoveryPolicy,
) -> Option<Event> {
    let event = match effect {
        Effect::StatDisk { target, path } => Event::Disk {
            target,
            state: file::disk_state(Path::new(path.as_str())),
            path,
        },
        Effect::WriteFile { id, path } => {
            let result = {
                let guard = cell.borrow();
                let ed = guard.as_ref();
                let buf = ed.buffer_by_id(id);
                file::save_doc(Path::new(path.as_str()), buf.eol(), buf.text())
                    .map_err(|e| e.to_string())
            };
            Event::Written { id, path, result }
        }
        Effect::ReadFile {
            target,
            path,
            max_size,
        } => {
            let result =
                file::read_raw(Path::new(path.as_str()), max_size).map_err(|e| e.to_string());
            Event::FileRead {
                target,
                path,
                result,
            }
        }
        Effect::ProbeRecovery { id, path } => {
            let pid = std::process::id();
            let result = match probe {
                RecoveryPolicy::Dir {
                    path: dir,
                    migrate_legacy,
                } => recovery::probe_directory(dir, path.as_str(), pid, *migrate_legacy),
                RecoveryPolicy::Disabled => Ok(None),
            };
            Event::RecoveryProbed {
                id,
                result: result.map_err(|e| e.to_string()),
            }
        }
        Effect::DeleteRecovery(cleanup) => {
            return recovery::remove_recovery_snapshots(cleanup)
                .err()
                .map(|error| {
                    Event::RecoveryCleanupFailed(format!("Cannot clean up crash backups: {error}"))
                });
        }
        Effect::RunShell { command, shell } => {
            Event::ShellDone(run_shell_capped(&command, &shell, MAX_SHELL_OUTPUT))
        }
        Effect::RunLua { name } => Event::LuaDone(match lua {
            None => Err(format!("No command named {name}")),
            // Nested Lua commands call `call_lua` directly; only dispatch from the core binds the API here.
            Some(lua) => lua::with_api(lua, Rc::clone(cell), probe.clone(), |lua| {
                lua::call_lua(lua, &name)
            })
            .map_err(|e| e.to_string()),
        }),
        // Reached from a Lua command, which runs inside the state that a reload would replace.
        Effect::ReloadInit | Effect::Suspend => {
            let message = if matches!(effect, Effect::ReloadInit) {
                "reload-init: not available from Lua"
            } else {
                "suspend-emacs: not available from Lua"
            };
            with_editor_cell(cell, |ed| (ed.set_message(message), ()));
            return None;
        }
    };
    Some(event)
}

/// The most bytes of stdout or stderr that a shell command may produce before it is killed.
const MAX_SHELL_OUTPUT: usize = 4 << 20;

/// Reads at most `cap + 1` bytes of `stream` on a thread and sends them with `index`.
fn spawn_reader(
    index: usize,
    stream: impl Read + Send + 'static,
    cap: usize,
    tx: mpsc::Sender<(usize, Vec<u8>)>,
) {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stream.take(cap as u64 + 1).read_to_end(&mut bytes);
        let _ = tx.send((index, bytes));
    });
}

fn run_shell_capped(command: &str, shell: &ShellSpec, cap: usize) -> Result<String, String> {
    let mut child = Command::new(shell.program())
        .args([shell.switch(), command])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Cannot run command: {e}"))?;
    let (tx, rx) = mpsc::channel();
    // Both streams are `Some`: the command was spawned with `Stdio::piped()` for each.
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    spawn_reader(0, stdout, cap, tx.clone());
    spawn_reader(1, stderr, cap, tx);
    let mut parts = [Vec::new(), Vec::new()];
    let mut too_long = false;
    for (index, bytes) in rx {
        if bytes.len() > cap {
            // Do not wait for the other stream: a surviving descendant of the shell
            // may hold its pipe open after the shell itself is killed.
            too_long = true;
            let _ = child.kill();
            break;
        }
        parts[index] = bytes;
    }
    let _ = child.wait();
    if too_long {
        return Err(format!(
            "Command output exceeds {cap} bytes; command killed"
        ));
    }
    let mut s = String::from_utf8_lossy(&parts[0]).into_owned();
    s.push_str(&String::from_utf8_lossy(&parts[1]));
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::effect::{ReadTarget, StatTarget};
    use crate::core::{DiskState, FilePath};

    #[test]
    fn effect_round_trip_yields_one_event_each() {
        use crate::core::{Config, Doc};

        let dir = tempfile::tempdir().unwrap();
        let path = FilePath::resolve("", dir.path().join("f.txt").to_str().unwrap());
        let ed = Editor::new(Config::default())
            .with_current_buffer(|b| b.with_text(Doc::from_bytes(b"hi")));
        let id = ed.buffer().id();
        let cell = Rc::new(RefCell::new(EditorSlot::new(ed)));
        let perform = |effect| super::perform(&cell, effect, None, &RecoveryPolicy::Disabled);

        let stat = perform(Effect::StatDisk {
            target: StatTarget::Save(id),
            path: path.clone(),
        });
        assert_eq!(
            stat,
            Some(Event::Disk {
                target: StatTarget::Save(id),
                path: path.clone(),
                state: DiskState::Unknown
            })
        );
        let write = perform(Effect::WriteFile {
            id,
            path: path.clone(),
        });
        assert!(matches!(
            write,
            Some(Event::Written {
                result: Ok(DiskState::Known { size: 2, .. }),
                ..
            })
        ));
        let read = perform(Effect::ReadFile {
            target: ReadTarget::Revert(id),
            path,
            max_size: 10,
        });
        assert!(matches!(
            read,
            Some(Event::FileRead {
                result: Ok(crate::core::ReadOutcome::Loaded { .. }),
                ..
            })
        ));
        let shell = perform(Effect::RunShell {
            command: "echo hi".to_owned(),
            shell: ShellSpec::default(),
        });
        assert!(matches!(shell, Some(Event::ShellDone(Ok(s))) if s.starts_with("hi")));
        let lua_missing = perform(Effect::RunLua {
            name: "nope".to_owned(),
        });
        assert_eq!(
            lua_missing,
            Some(Event::LuaDone(Err("No command named nope".to_owned())))
        );
    }

    #[test]
    fn lua_effect_binds_the_editor_api() {
        let lua = lua::new_state().unwrap();
        let (ed, result) = run_source(
            Editor::default(),
            &lua,
            "=test",
            r#"command("greet", function() message("hi") end)"#,
            &RecoveryPolicy::Disabled,
        );
        result.unwrap();
        let cell = Rc::new(RefCell::new(EditorSlot::new(ed)));
        let event = perform(
            &cell,
            Effect::RunLua {
                name: "greet".to_owned(),
            },
            Some(&lua),
            &RecoveryPolicy::Disabled,
        );
        assert_eq!(event, Some(Event::LuaDone(Ok(()))));
        assert_eq!(cell.borrow().as_ref().message(), "hi");
    }

    #[test]
    fn exhausted_lua_heap_does_not_skip_native_writes() {
        use crate::core::Config;

        let lua = lua::new_state().unwrap();
        let ed = Editor::new(Config::default()).insert_at(0, b"hi");
        assert!(ed.buffer().modified());
        let (ed, result) = run_source(
            ed,
            &lua,
            "=test",
            "held = string.rep('x', 1000000)",
            &RecoveryPolicy::Disabled,
        );
        result.unwrap();
        lua.gc_collect().unwrap();
        lua.set_memory_limit(lua.used_memory()).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("saved.txt");
        let id = ed.buffer().id();
        let ed = perform_all(
            ed,
            Some(&lua),
            vec![
                Effect::RunLua {
                    name: "test".to_owned(),
                },
                Effect::WriteFile {
                    id,
                    path: FilePath::resolve("", path.to_str().unwrap()),
                },
            ],
            &RecoveryPolicy::Disabled,
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"hi");
        assert!(!ed.buffer().modified());
    }

    #[test]
    fn endless_shell_output_is_cut_off() {
        let endless = if cfg!(windows) {
            "for /L %i in (1,0,2) do @echo xxxxxxxx"
        } else {
            "yes"
        };
        let result = run_shell_capped(endless, &ShellSpec::default(), 1024);
        assert!(matches!(result, Err(e) if e.contains("exceeds 1024 bytes")));
        let ok = run_shell_capped("echo hi", &ShellSpec::default(), 1024);
        assert!(matches!(ok, Ok(s) if s.starts_with("hi")));

        let exact = if cfg!(windows) {
            "<nul set /p=12345"
        } else {
            "printf 12345"
        };
        let at_cap = run_shell_capped(exact, &ShellSpec::default(), 5);
        assert_eq!(at_cap.unwrap(), "12345");
    }

    #[test]
    fn reload_init_is_handed_to_the_session_and_refused_elsewhere() {
        use crate::core::Config;
        let ed = Editor::new(Config::default());
        let (ed, outcome) = handle_interactive(
            ed,
            None,
            Event::Run("reload-init".to_owned()),
            false,
            &RecoveryPolicy::Disabled,
        );
        assert!(matches!(outcome, ShellOutcome::ReloadInit));
        assert_eq!(ed.message(), "");

        let ed = super::test_helpers::handle(ed, None, Event::Run("reload-init".to_owned()));
        assert_eq!(ed.message(), "reload-init: not available from Lua");
    }

    #[test]
    fn suspend_emacs_is_handed_to_the_session() {
        use crate::core::Config;
        let ed = Editor::new(Config::default());
        let (ed, outcome) = handle_interactive(
            ed,
            None,
            Event::Run("suspend-emacs".to_owned()),
            false,
            &RecoveryPolicy::Disabled,
        );
        assert!(matches!(outcome, ShellOutcome::Suspend));
        assert_eq!(ed.message(), "");

        let ed = super::test_helpers::handle(ed, None, Event::Run("suspend-emacs".to_owned()));
        assert_eq!(ed.message(), "suspend-emacs: not available from Lua");
    }

    #[test]
    fn nested_lua_effects_keep_the_recovery_policy() {
        let dir = tempfile::tempdir().unwrap();
        let not_a_dir = dir.path().join("file");
        std::fs::write(&not_a_dir, b"not a directory").unwrap();
        let lua = lua::new_state().unwrap();
        let nested_probe = lua
            .create_function(|lua, ()| {
                let (cell, probe) = {
                    let context = lua::active_context(lua)?;
                    (Rc::clone(&context.cell), context.probe.clone())
                };
                let id = cell.borrow().as_ref().buffer().id();
                perform_effects(
                    &cell,
                    Some(lua),
                    vec![Effect::ProbeRecovery {
                        id,
                        path: FilePath::resolve("", "test.txt"),
                    }],
                    &probe,
                );
                Ok(())
            })
            .unwrap();
        lua.globals().set("nested_probe", nested_probe).unwrap();
        let (ed, result) = run_source(
            Editor::default(),
            &lua,
            "=test",
            "command('probe', nested_probe)",
            &RecoveryPolicy::Disabled,
        );
        result.unwrap();
        for (probe, fails) in [
            (RecoveryPolicy::explicit(not_a_dir), true),
            (RecoveryPolicy::Disabled, false),
        ] {
            let (from_source, result) =
                run_source(ed.clone(), &lua, "=init.lua", "run('probe')", &probe);
            result.unwrap();
            assert_eq!(from_source.message().contains("Cannot recover"), fails);
            let ed = perform_all(
                ed.clone(),
                Some(&lua),
                vec![Effect::RunLua {
                    name: "probe".to_owned(),
                }],
                &probe,
            );
            assert_eq!(
                ed.message().contains("Cannot recover"),
                fails,
                "{}",
                ed.message()
            );
        }
    }

    #[test]
    fn with_editor_cell_poisons_slot_on_panic() {
        use crate::core::Config;
        let cell = RefCell::new(EditorSlot::new(Editor::new(Config::default())));
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_editor_cell(&cell, |_ed| -> (Editor, ()) { panic!("boom") });
        }));
        assert!(res.is_err());
        assert!(matches!(&*cell.borrow(), EditorSlot::Poisoned));

        let second = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_editor_cell(&cell, |ed| (ed, ()));
        }));
        let msg = second
            .unwrap_err()
            .downcast_ref::<&str>()
            .copied()
            .unwrap_or("");
        assert!(msg.contains("poisoned"), "unexpected panic message: {msg}");
    }
}

#[cfg(test)]
pub(crate) mod test_helpers {
    use super::{RecoveryPolicy, perform_all};
    use crate::core::effect::Event;
    use crate::core::{Code, Editor, Key, doc_range_bytes, parse_key, parse_key_seq, step};
    use mlua::Lua;

    pub(crate) fn bootstrap(ed: Editor, lua: &Lua) -> Editor {
        super::lua::bootstrap(ed, lua, &RecoveryPolicy::Disabled)
    }

    pub(crate) fn handle(ed: Editor, lua: Option<&Lua>, event: Event) -> Editor {
        let (ed, effects) = step(ed, event);
        perform_all(ed, lua, effects, &RecoveryPolicy::Disabled)
    }

    pub(crate) fn press(ed: Editor, key: Key) -> Editor {
        handle(ed, None, Event::Key(key))
    }

    pub(crate) fn keys(mut ed: Editor, s: &str) -> Editor {
        for tok in s.split_whitespace() {
            ed = press(ed, parse_key(tok).unwrap());
        }
        ed
    }

    pub(crate) fn typ(mut ed: Editor, s: &str) -> Editor {
        for c in s.chars() {
            let code = if c == '\n' {
                Code::Enter
            } else {
                Code::Char(c)
            };
            ed = press(ed, Key::plain(code));
        }
        ed
    }

    pub(crate) fn text(ed: &Editor) -> String {
        let doc = ed.buffer().text();
        String::from_utf8_lossy(&doc_range_bytes(doc, 0..doc.total_bytes())).into_owned()
    }

    pub(crate) fn bound(ed: &Editor, keys: &str) -> Option<String> {
        ed.keymap()
            .lookup(&parse_key_seq(keys).unwrap())
            .map(str::to_owned)
    }
}
