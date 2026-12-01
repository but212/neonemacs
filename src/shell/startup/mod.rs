//! Startup: command-line parsing, `init.lua` loading, and opening startup files (§12).

mod args;
mod init;
pub(crate) mod open;

pub use args::{FileArg, Invocation, USAGE, parse_args};
pub(crate) use init::configure;
pub use init::{InitSource, init_source};
pub use open::open_files;

use super::{RecoveryPolicy, SessionConfig, session::ShellSession};
use std::path::Path;

/// Configures the editor and opens startup files with the same recovery policy as the session.
///
/// # Errors
/// Returns `mlua::Error` if initializing Lua fails.
pub fn start_session(
    cwd: &Path,
    source: InitSource,
    files: &[FileArg],
) -> mlua::Result<ShellSession> {
    let probe = RecoveryPolicy::from_env();
    let (ed, lua) = init::start(cwd, source, &probe)?;
    let ed = open::open_files(ed, Some(&lua), files, &probe);
    Ok(ShellSession::start(
        ed,
        lua,
        SessionConfig {
            recovery: probe,
            ..SessionConfig::default()
        },
    ))
}
