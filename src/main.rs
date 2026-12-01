//! Entry point: terminal setup and restore, and the event loop (§5, §12, §13).

#![forbid(unsafe_code)]

use neonemacs::shell::startup::{
    FileArg, Invocation, USAGE, init_source, parse_args, start_session,
};
use neonemacs::shell::terminal::TerminalGuard;
use std::env;
use std::io::{self, Write};

fn run(files: &[FileArg]) -> io::Result<()> {
    let session = start_session(&env::current_dir()?, init_source(), files)
        .map_err(|e| io::Error::other(e.to_string()))?;
    let mut guard = TerminalGuard::enter()?;
    session.run(&mut io::stdout(), &mut guard)
}

fn main() {
    match parse_args(env::args_os().skip(1)) {
        Ok(Invocation::Run(files)) => {
            if let Err(e) = run(&files) {
                eprintln!("neonemacs: {e}");
                std::process::exit(1);
            }
        }
        Ok(Invocation::Version) => {
            let _ = writeln!(io::stdout(), "neonemacs {}", env!("CARGO_PKG_VERSION"));
        }
        Ok(Invocation::Help) => {
            let _ = write!(io::stdout(), "{USAGE}");
        }
        Err(e) => {
            eprintln!("neonemacs: {e}");
            std::process::exit(2);
        }
    }
}
