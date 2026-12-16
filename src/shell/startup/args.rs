//! Command-line parsing (§12). Pure: no I/O, so every rule is tested here.

use std::ffi::OsStr;
use std::num::NonZeroUsize;
use std::path::PathBuf;

pub const USAGE: &str = "\
Usage: neonemacs [OPTION] [+LINE] [FILE]...

  -v, --version  print the version and exit
  -h, --help     print this help and exit
  --             treat the following arguments as files
  +LINE FILE     open FILE at LINE
";

/// One file argument with the line from a preceding `+n`, if any.
#[derive(Debug, PartialEq, Eq)]
pub struct FileArg {
    pub path: PathBuf,
    pub line: Option<NonZeroUsize>,
}

/// What the command line asks for (§12). `Version` and `Help` never start the editor.
#[derive(Debug, PartialEq, Eq)]
pub enum Invocation {
    Run(Vec<FileArg>),
    Version,
    Help,
}

/// Arguments in order (§12). A `+n` applies to the file right after it (A6).
/// The first `-v` or `-h` returns at once, so an earlier argument error still wins.
///
/// # Errors
/// Returns an error message if any line number or flag is invalid.
pub fn parse_args(args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Result<Invocation, String> {
    let mut files = Vec::new();
    let mut line = None;
    let mut options_open = true;
    for arg in args {
        let arg = arg.as_ref();
        if let Some(s) = arg.to_str() {
            if let Some(n) = s.strip_prefix('+') {
                let n = n
                    .parse::<NonZeroUsize>()
                    .map_err(|_| format!("invalid line number: {s}"))?;
                line = Some(n);
                continue;
            } else if options_open && s == "--" {
                options_open = false;
                continue;
            } else if options_open && s.starts_with('-') {
                return match s {
                    "-v" | "--version" => Ok(Invocation::Version),
                    "-h" | "--help" => Ok(Invocation::Help),
                    _ => Err(format!("unknown option: {s}")),
                };
            }
        }
        files.push(FileArg {
            path: PathBuf::from(arg),
            line: line.take(),
        });
    }
    if line.is_some() {
        return Err("+n must be followed by a file".to_owned());
    }
    Ok(Invocation::Run(files))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args() {
        assert_eq!(
            parse_args(["a.txt", "+3", "b.txt", "c.txt"]),
            Ok(Invocation::Run(vec![
                FileArg {
                    path: PathBuf::from("a.txt"),
                    line: None
                },
                FileArg {
                    path: PathBuf::from("b.txt"),
                    line: NonZeroUsize::new(3)
                },
                FileArg {
                    path: PathBuf::from("c.txt"),
                    line: None
                },
            ]))
        );
    }

    #[test]
    fn args_adversarial_rejections_and_boundaries() {
        assert_eq!(parse_args([] as [&str; 0]), Ok(Invocation::Run(vec![])));
        assert_eq!(
            parse_args(["+1", "file.txt"]),
            Ok(Invocation::Run(vec![FileArg {
                path: PathBuf::from("file.txt"),
                line: NonZeroUsize::new(1)
            }]))
        );
        // Rejections:
        assert!(parse_args(["+0", "a"]).is_err());
        assert!(parse_args(["+-1", "a"]).is_err());
        assert!(parse_args(["+abc", "a"]).is_err());
        assert!(parse_args(["+", "a"]).is_err());
        assert!(parse_args(["+  1", "a"]).is_err());
        assert!(parse_args(["+18446744073709551616", "a"]).is_err());
        assert!(parse_args(["+3"]).is_err());
        assert!(parse_args(["a", "+3"]).is_err());
    }

    #[test]
    fn version_and_help_flags() {
        assert_eq!(parse_args(["-v"]), Ok(Invocation::Version));
        assert_eq!(parse_args(["--version"]), Ok(Invocation::Version));
        assert_eq!(parse_args(["-h"]), Ok(Invocation::Help));
        assert_eq!(parse_args(["--help"]), Ok(Invocation::Help));
    }

    #[test]
    fn first_version_or_help_flag_wins_even_after_files() {
        assert_eq!(parse_args(["a.txt", "-v"]), Ok(Invocation::Version));
        assert_eq!(parse_args(["-v", "-h"]), Ok(Invocation::Version));
        assert_eq!(parse_args(["-h", "-v"]), Ok(Invocation::Help));
    }

    #[test]
    fn earlier_argument_error_wins_over_flag() {
        assert_eq!(
            parse_args(["+0", "-v"]).unwrap_err(),
            "invalid line number: +0"
        );
    }

    #[test]
    fn unknown_options_are_errors() {
        for arg in ["-x", "--foo", "-", "--versoin"] {
            assert_eq!(
                parse_args([arg]).unwrap_err(),
                format!("unknown option: {arg}")
            );
        }
        assert_eq!(
            parse_args(["a.txt", "-x"]).unwrap_err(),
            "unknown option: -x"
        );
    }

    #[test]
    fn double_dash_makes_later_dash_arguments_files() {
        assert_eq!(
            parse_args(["--", "-x", "-v", "--", "-"]),
            Ok(Invocation::Run(vec![
                FileArg {
                    path: PathBuf::from("-x"),
                    line: None
                },
                FileArg {
                    path: PathBuf::from("-v"),
                    line: None
                },
                FileArg {
                    path: PathBuf::from("--"),
                    line: None
                },
                FileArg {
                    path: PathBuf::from("-"),
                    line: None
                },
            ]))
        );
        // A pending `+n` before `--` still applies to the next file.
        assert_eq!(
            parse_args(["+3", "--", "-x"]),
            Ok(Invocation::Run(vec![FileArg {
                path: PathBuf::from("-x"),
                line: NonZeroUsize::new(3)
            }]))
        );
        assert_eq!(
            parse_args(["--", "+3", "f"]),
            Ok(Invocation::Run(vec![FileArg {
                path: PathBuf::from("f"),
                line: NonZeroUsize::new(3)
            }]))
        );
        // `--` does not hide the `+n` rules.
        assert_eq!(
            parse_args(["--", "+0", "f"]).unwrap_err(),
            "invalid line number: +0"
        );
        assert_eq!(
            parse_args(["+3", "--"]).unwrap_err(),
            "+n must be followed by a file"
        );
    }

    #[test]
    fn os_strings_parse_flags_and_files() {
        use std::ffi::OsString;
        let args = [
            OsString::from("+2"),
            OsString::from("note.txt"),
            OsString::from("-v"),
        ];
        let args = args.into_iter().chain(core::iter::once_with(|| {
            panic!("version should not consume later arguments")
        }));
        assert_eq!(parse_args(args), Ok(Invocation::Version));

        let files = [OsString::from("+4"), OsString::from("main.rs")];
        assert_eq!(
            parse_args(files),
            Ok(Invocation::Run(vec![FileArg {
                path: PathBuf::from("main.rs"),
                line: NonZeroUsize::new(4),
            }]))
        );
    }
}
