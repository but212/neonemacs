//! Reads `init.lua` from the config directory and builds the configured editor (U2).
//!
//! The file is classified once, in `read_init` (I-55). `configure` then applies it whole or not at
//! all (I-54). A failed candidate is discarded. Only startup builds a bundled fallback.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use mlua::Lua;

use crate::core::{Editor, record_init_error};
use crate::shell::{RecoveryPolicy, lua, run_source, xdg_env_path};

/// What was found at the `init.lua` path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitSource {
    /// No config directory is known, or the file does not exist.
    Absent,
    /// The file exists but cannot be used: an I/O error, or bytes that are not UTF-8.
    Unreadable {
        reason: String,
    },
    Loaded(String),
}

fn read_init_path(path: Option<&Path>) -> InitSource {
    let Some(path) = path else {
        return InitSource::Absent;
    };
    match fs::read(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => InitSource::Absent,
        Err(e) => InitSource::Unreadable {
            reason: format!("cannot read {}: {e}", path.display()),
        },
        Ok(bytes) => String::from_utf8(bytes).map_or_else(
            |_| InitSource::Unreadable {
                reason: format!("{} is not valid UTF-8", path.display()),
            },
            InitSource::Loaded,
        ),
    }
}

/// Reads `init.lua` from the path that the environment gives.
#[must_use]
pub fn init_source() -> InitSource {
    read_init_path(xdg_env_path("XDG_CONFIG_HOME", &[".config"], "init.lua").as_deref())
}

/// The editor and Lua state with only the bundled scripts applied.
fn bundled(ed: Editor, cwd: &Path, probe: &RecoveryPolicy) -> mlua::Result<(Editor, Lua)> {
    let cwd = cwd
        .to_str()
        .ok_or_else(|| mlua::Error::external("working directory path is not valid UTF-8"))?
        .to_owned();
    let lua = lua::new_state()?;
    let ed = lua::bootstrap(ed.with_cwd(cwd), &lua, probe);
    Ok((ed, lua))
}

/// The `init.lua:<line>:` that `line` holds, if any.
fn position(line: &str) -> Option<&str> {
    const CHUNK: &str = "init.lua:";
    let start = line.find(CHUNK)?;
    let rest = &line[start + CHUNK.len()..];
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    (digits > 0 && rest[digits..].starts_with(':'))
        .then(|| &line[start..=start + CHUNK.len() + digits])
}

/// The whole text of `e`, with a first line that names `init.lua:<line>:` (I-55). An error that
/// an API function returns holds its line only in the traceback, so the innermost `init.lua`
/// frame is put in front.
fn located(e: &mlua::Error) -> String {
    let text = e.to_string();
    let mut lines = text.lines();
    if lines.next().is_some_and(|first| position(first).is_some()) {
        return text;
    }
    match lines.find_map(position) {
        Some(at) => format!("{at} {text}"),
        None => text,
    }
}

#[derive(Debug)]
pub enum ConfigureError {
    Bootstrap(mlua::Error),
    Rejected(String),
}

impl ConfigureError {
    pub(crate) fn into_message(self) -> String {
        match self {
            Self::Bootstrap(error) => error.to_string(),
            Self::Rejected(reason) => reason,
        }
    }
}

/// Builds an isolated candidate. A rejected source returns its diagnostic, not a fallback (I-54).
pub fn configure(
    cwd: &Path,
    source: InitSource,
    probe: &RecoveryPolicy,
) -> Result<(Editor, Lua), ConfigureError> {
    let text = match source {
        InitSource::Unreadable { reason } => return Err(ConfigureError::Rejected(reason)),
        InitSource::Absent => {
            return bundled(Editor::default(), cwd, probe).map_err(ConfigureError::Bootstrap);
        }
        InitSource::Loaded(text) => text,
    };
    Editor::configure_startup(|ed| {
        let (ed, lua) = bundled(ed, cwd, probe).map_err(ConfigureError::Bootstrap)?;
        let (ed, result) = run_source(ed, &lua, "=init.lua", &text, probe);
        result.map_err(|e| ConfigureError::Rejected(located(&e)))?;
        Ok((ed, lua))
    })
}

/// Builds the editor a session starts with. A rejected `init.lua` is logged and echoed (I-55).
///
/// # Errors
/// Returns `mlua::Error` if a Lua state cannot be created.
pub fn start(
    cwd: &Path,
    source: InitSource,
    probe: &RecoveryPolicy,
) -> mlua::Result<(Editor, Lua)> {
    match configure(cwd, source, probe) {
        Ok(candidate) => Ok(candidate),
        Err(ConfigureError::Bootstrap(error)) => Err(error),
        Err(ConfigureError::Rejected(reason)) => {
            let (ed, lua) = bundled(Editor::default(), cwd, probe)?;
            Ok((record_init_error(ed, &reason), lua))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Eol, doc_range_bytes, parse_key_seq};
    use crate::shell::xdg_path;
    use std::ffi::OsStr;

    fn read_init(xdg: Option<&OsStr>, home: Option<&Path>) -> InitSource {
        read_init_path(xdg_path(xdg, home, &[".config"], "init.lua").as_deref())
    }

    fn loaded(src: &str) -> Result<(Editor, Lua), ConfigureError> {
        configure(
            Path::new(""),
            InitSource::Loaded(src.to_owned()),
            &RecoveryPolicy::Disabled,
        )
    }

    #[test]
    fn only_a_missing_file_is_absent() {
        // I-55
        assert_eq!(read_init(None, None), InitSource::Absent);

        let dir = tempfile::tempdir().unwrap();
        let xdg = Some(dir.path().as_os_str());
        assert_eq!(read_init(xdg, None), InitSource::Absent);

        let config_dir = dir.path().join("neonemacs");
        fs::create_dir_all(&config_dir).unwrap();
        let init_file = config_dir.join("init.lua");
        assert_eq!(read_init(xdg, None), InitSource::Absent);

        fs::write(&init_file, "set(\"fill-column\", 85)").unwrap();
        assert_eq!(
            read_init(xdg, None),
            InitSource::Loaded("set(\"fill-column\", 85)".to_owned())
        );

        // CP949 bytes of a Korean comment.
        fs::write(&init_file, b"-- \xc7\xd1\xb1\xdb\n").unwrap();
        let InitSource::Unreadable { reason } = read_init(xdg, None) else {
            panic!("non-UTF-8 bytes must be unreadable");
        };
        assert!(reason.ends_with("is not valid UTF-8"), "{reason}");

        fs::remove_file(&init_file).unwrap();
        fs::create_dir(&init_file).unwrap();
        let InitSource::Unreadable { reason } = read_init(xdg, None) else {
            panic!("a directory must be unreadable");
        };
        assert!(reason.starts_with("cannot read "), "{reason}");
    }

    #[test]
    fn a_source_applies_whole() {
        let (ed, _) =
            loaded("set(\"fill-column\", 85)\nbind(\"C-x 9\", \"forward-char\")").unwrap();
        assert_eq!(ed.config().fill_column(), 85);
        assert_eq!(
            ed.keymap().lookup(&parse_key_seq("C-x 9").unwrap()),
            Some("forward-char")
        );
        assert_eq!(ed.message(), "");
    }

    #[test]
    fn a_reserved_binding_rejects_the_init_candidate() {
        let source = InitSource::Loaded(
            "set(\"fill-column\", 85)\nbind(\"C-x C-g\", \"forward-char\")".to_owned(),
        );
        let (ed, _) = start(Path::new(""), source, &RecoveryPolicy::Disabled).unwrap();
        assert_ne!(ed.config().fill_column(), 85);
        assert_eq!(ed.keymap().lookup(&parse_key_seq("C-x C-g").unwrap()), None);
    }

    fn first_line_of_rejection(src: &str) -> String {
        let Err(ConfigureError::Rejected(text)) = loaded(src) else {
            panic!("{src} must be rejected");
        };
        text.lines().next().unwrap_or_default().to_owned()
    }

    #[test]
    fn every_lua_error_names_its_line_on_the_first_line() {
        // I-55: an error that an API function returns carries its line only in the traceback.
        let first = first_line_of_rejection("local x = 1\nset(\"nope\", 1)");
        assert!(first.starts_with("init.lua:2: "), "{first}");
        assert!(first.contains("unknown setting: nope"), "{first}");

        // The innermost `init.lua` frame is the one named.
        let first =
            first_line_of_rejection("local function f()\n  bind(\"bogus\", \"x\")\nend\nf()");
        assert!(first.starts_with("init.lua:2: "), "{first}");

        // An error that already names its line is left as it is.
        let first = first_line_of_rejection("local x = 1\nerror(\"boom\")");
        assert_eq!(first.matches("init.lua:2:").count(), 1, "{first}");
    }

    #[test]
    fn a_failing_source_applies_nothing() {
        // I-54: the statements before the error are not kept.
        let script = "set(\"fill-column\", 85)\nbind(\"C-x 9\", \"forward-char\")\n\
                      command(\"mine\", function() end)\nerror(\"boom\")";
        let Err(ConfigureError::Rejected(text)) = loaded(script) else {
            panic!("a runtime error must be rejected without a candidate");
        };
        assert!(text.contains("init.lua:4:"), "{text}");
        assert!(text.contains("boom"), "{text}");
        let (ed, lua) = start(
            Path::new(""),
            InitSource::Loaded(script.to_owned()),
            &RecoveryPolicy::Disabled,
        )
        .unwrap();
        assert_eq!(ed.config().fill_column(), 70);
        assert_eq!(ed.keymap().lookup(&parse_key_seq("C-x 9").unwrap()), None);
        assert!(lua::call_lua(&lua, "mine").is_err());
        // The bundled scripts are still there.
        assert_eq!(
            ed.keymap().lookup(&parse_key_seq("C-x 2").unwrap()),
            Some("split-window-below")
        );

        let syntax_error = loaded("set(\"fill-column\", 85)\nfunction bad_syntax(");
        assert!(
            matches!(syntax_error, Err(ConfigureError::Rejected(text)) if text.contains("init.lua:2:"))
        );
    }

    #[test]
    fn an_absent_or_unreadable_source_gives_the_bundled_settings() {
        let (ed, _) =
            configure(Path::new(""), InitSource::Absent, &RecoveryPolicy::Disabled).unwrap();
        assert_eq!(
            ed.keymap().lookup(&parse_key_seq("C-x 2").unwrap()),
            Some("split-window-below")
        );

        let source = InitSource::Unreadable {
            reason: "cannot read x".to_owned(),
        };
        assert!(
            matches!(configure(Path::new(""), source.clone(), &RecoveryPolicy::Disabled), Err(ConfigureError::Rejected(reason)) if reason == "cannot read x")
        );
        let (ed, _) = start(Path::new(""), source, &RecoveryPolicy::Disabled).unwrap();
        assert_eq!(
            ed.keymap().lookup(&parse_key_seq("C-x 2").unwrap()),
            Some("split-window-below")
        );
    }

    #[test]
    fn default_eol_reaches_the_scratch_buffer() {
        let (ed, _) = loaded("set(\"default-eol\", \"crlf\")").unwrap();
        assert_eq!(ed.buffer().name(), "*scratch*");
        assert_eq!(ed.buffer().eol(), Eol::Crlf);
        assert!(!ed.buffer().modified());
    }

    #[test]
    fn default_eol_reaches_a_read_only_startup_scratch() {
        let (ed, _) = loaded(r#"set("default-eol", "crlf"); run("view-mode")"#).unwrap();
        assert!(ed.buffer().view_only());
        assert_eq!(ed.buffer().eol(), Eol::Crlf);
        assert!(!ed.buffer().modified());
        assert!(ed.buffer().undo().groups().is_empty());
    }

    #[test]
    fn default_eol_reaches_scratch_after_text_only_undo() {
        let (ed, _) =
            loaded(r#"buffer.insert(0, "x"); run("undo"); set("default-eol", "crlf")"#).unwrap();
        assert_eq!(ed.buffer().text().total_bytes(), 0);
        assert!(!ed.buffer().modified());
        assert_eq!(ed.buffer().eol(), Eol::Crlf);
    }

    #[test]
    fn default_eol_does_not_override_an_undone_eol_edit() {
        let (ed, _) =
            loaded(r#"run("toggle-eol"); run("undo"); set("default-eol", "crlf")"#).unwrap();
        assert!(!ed.buffer().modified());
        assert_eq!(ed.buffer().eol(), Eol::Lf);
    }

    #[test]
    fn default_eol_does_not_undo_an_eol_that_init_set_on_scratch() {
        let (ed, _) = loaded("run(\"toggle-eol\")").unwrap();
        assert_eq!(ed.buffer().eol(), Eol::Crlf);
    }

    #[test]
    fn file_and_process_libraries_are_not_reachable_from_init() {
        // I-57
        for src in ["io.open(\"x\")", "os.execute(\"x\")", "dofile(\"x\")"] {
            assert!(
                matches!(loaded(src), Err(ConfigureError::Rejected(_))),
                "{src}"
            );
        }
    }

    #[test]
    fn start_logs_a_rejected_init_and_stays_silent_otherwise() {
        // I-55
        let rejected = InitSource::Loaded("local x = 1\nerror(\"boom\")".to_owned());
        let (ed, _) = start(Path::new(""), rejected, &RecoveryPolicy::Disabled).unwrap();
        assert!(ed.message().starts_with("init.lua: "), "{}", ed.message());
        assert!(ed.message().contains("init.lua:2:"), "{}", ed.message());
        assert!(!ed.message().contains('\n'));
        let log = ed.buffers().find_by_name("*init-log*").unwrap();
        let log =
            String::from_utf8(doc_range_bytes(log.text(), 0..log.text().total_bytes())).unwrap();
        assert!(log.contains("init.lua:2:") && log.contains("boom"), "{log}");
        assert_eq!(ed.buffer().name(), "*scratch*");

        let unreadable = InitSource::Unreadable {
            reason: "cannot read x".to_owned(),
        };
        let (ed, _) = start(Path::new(""), unreadable, &RecoveryPolicy::Disabled).unwrap();
        assert_eq!(ed.message(), "init.lua: cannot read x");

        for quiet in [InitSource::Absent, InitSource::Loaded(String::new())] {
            let (ed, _) = start(Path::new(""), quiet, &RecoveryPolicy::Disabled).unwrap();
            assert_eq!(ed.message(), "");
            assert!(ed.buffers().find_by_name("*init-log*").is_none());
        }
    }

    #[test]
    fn position_requires_digits_followed_by_colon() {
        assert_eq!(position("init.lua:12: boom"), Some("init.lua:12:"));
        assert_eq!(position("init.lua:: boom"), None);
        assert_eq!(position("init.lua:12x boom"), None);
    }
}
