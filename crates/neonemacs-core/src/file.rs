//! Buffer backing, and the buffer that a file read produces. Pure: the bytes come from the shell.

use crate::Doc;
use crate::eol::Eol;
use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskState {
    Known(DiskCheckpoint),
    /// The path was observed to be absent.
    Missing,
    /// No reliable baseline was recorded.
    Unknown,
}

/// File metadata shared by reads, inspections, and successful write replies (I-05).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskCheckpoint {
    pub mtime: Duration,
    pub size: u64,
}

impl From<DiskCheckpoint> for DiskState {
    fn from(checkpoint: DiskCheckpoint) -> Self {
        Self::Known(checkpoint)
    }
}

/// A lexically resolved path key for a file-backed buffer (I-37).
/// `resolve` is its only constructor. The key can be relative and does not identify filesystem aliases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePath(String);

const fn is_sep(b: u8) -> bool {
    b == b'/' || b == b'\\'
}

/// Splits a path into `(prefix, has_root, rest)`.
/// Recognizes Windows drive (`C:`) and UNC (`\\server\share` / `//server/share`) prefixes.
fn split_prefix(path: &str) -> (&str, bool, &str) {
    let bytes = path.as_bytes();
    if bytes.len() >= 3 && is_sep(bytes[0]) && is_sep(bytes[1]) && !is_sep(bytes[2]) {
        // UNC: `\\server\share` or `//server/share`
        let after_slashes = &path[2..];
        if let Some(s_end) = after_slashes.find(['/', '\\']) {
            let after_server = &after_slashes[s_end + 1..];
            let share_end = after_server.find(['/', '\\']).unwrap_or(after_server.len());
            let prefix_len = 2 + s_end + 1 + share_end;
            let rest = &path[prefix_len..];
            let rest = rest.strip_prefix(['/', '\\']).unwrap_or(rest);
            return (&path[..prefix_len], true, rest);
        }
        return (path, true, "");
    }
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let rest = &path[2..];
        let has_root = rest.as_bytes().first().is_some_and(|&b| is_sep(b));
        let rest = if has_root { &rest[1..] } else { rest };
        return (&path[..2], has_root, rest);
    }
    let has_root = bytes.first().is_some_and(|&b| is_sep(b));
    let rest = if has_root { &path[1..] } else { path };
    ("", has_root, rest)
}

impl FilePath {
    /// Joins `input` onto `cwd` and folds the result lexically: `.` is dropped and `..` removes the
    /// component before it. A relative path keeps the `..` it cannot fold. No link is followed, so
    /// the function is pure (I-14).
    #[must_use]
    pub fn resolve(cwd: &str, input: &str) -> Self {
        let (cwd_prefix, cwd_root, cwd_rest) = split_prefix(cwd);
        let (in_prefix, in_root, in_rest) = split_prefix(input);

        let (prefix, has_root, base) =
            if !in_prefix.is_empty() && (in_root || !in_prefix.eq_ignore_ascii_case(cwd_prefix)) {
                (in_prefix, in_root, "")
            } else if in_root {
                (cwd_prefix, true, "")
            } else {
                (cwd_prefix, cwd_root, cwd_rest)
            };

        let mut segments = Vec::new();
        for segment in base.split(['/', '\\']).chain(in_rest.split(['/', '\\'])) {
            match segment {
                "" | "." => {}
                ".." => {
                    if segments.last().is_some_and(|&s| s != "..") {
                        segments.pop();
                    } else if !has_root {
                        segments.push("..");
                    }
                }
                s => segments.push(s),
            }
        }

        let mut out = prefix.replace('\\', "/");
        if has_root {
            out.push('/');
        }
        for (index, segment) in segments.into_iter().enumerate() {
            if index != 0 {
                out.push('/');
            }
            out.push_str(segment);
        }
        Self(out)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The buffer name for this path: its last normal segment, or the whole path when it has none.
    #[must_use]
    pub(crate) fn buffer_name(&self) -> &str {
        let (_, _, rest) = split_prefix(&self.0);
        rest.trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|&s| !matches!(s, "" | "." | ".."))
            .unwrap_or(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOutcome {
    Missing,
    Loaded {
        doc: Doc,
        checkpoint: Option<DiskCheckpoint>,
        /// Detected line ending mode (`None` if no `\n` was seen).
        eol: Option<Eol>,
    },
    /// The body was not read. Both sizes refer to the read request.
    TooLarge {
        len: u64,
        max_size: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backing {
    None,
    /// The `*scratch*` buffer (I-42). Only the core can construct this variant directly.
    #[non_exhaustive]
    Scratch {},
    File {
        path: FilePath,
        disk: DiskState,
    },
}

impl Backing {
    #[must_use]
    pub const fn is_scratch(&self) -> bool {
        matches!(self, Self::Scratch { .. })
    }

    #[must_use]
    pub fn path(&self) -> Option<&str> {
        self.resolved_path().map(FilePath::as_str)
    }

    #[must_use]
    pub(crate) const fn resolved_path(&self) -> Option<&FilePath> {
        match self {
            Self::File { path, .. } => Some(path),
            Self::None | Self::Scratch { .. } => None,
        }
    }

    #[must_use]
    pub const fn disk(&self) -> DiskState {
        match self {
            Self::File { disk, .. } => *disk,
            Self::None | Self::Scratch { .. } => DiskState::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{encode_doc_eol, eol::EolStreamDecoder};
    use memchr::memchr_iter;

    impl ReadOutcome {
        /// Decodes `raw` bytes into a `ReadOutcome::Loaded` for tests.
        ///
        /// # Panics
        ///
        /// Panics if decoding or allocation fails.
        #[must_use]
        pub fn from_bytes(checkpoint: Option<DiskCheckpoint>, raw: &[u8]) -> Self {
            let (doc, eol) = EolStreamDecoder::new()
                .try_push_chunk(raw)
                .unwrap()
                .try_finish()
                .unwrap();
            Self::Loaded {
                doc,
                checkpoint,
                eol,
            }
        }
    }

    #[test]
    fn scratch_backing_has_no_file() {
        let b = Backing::Scratch {};
        assert!(b.is_scratch());
        assert_eq!(b.path(), None);
        assert_eq!(b.disk(), DiskState::Unknown);
        assert!(!Backing::None.is_scratch());
    }

    #[test]
    fn resolve_normalizes_paths_and_windows_prefixes() {
        let cases = [
            ("/w", "./a.txt", "/w/a.txt"),
            ("/w", "a.txt", "/w/a.txt"),
            ("/w", "/w/./a.txt", "/w/a.txt"),
            ("/w", "../w/a.txt", "/w/a.txt"),
            ("/w", "a/../b.txt", "/w/b.txt"),
            ("/w", "/..", "/"),
            ("", "../x", "../x"),
            ("", "a/../../x", "../x"),
            (r"C:\work\proj", r"..\other\a.txt", "C:/work/other/a.txt"),
            (r"C:\work", r"C:\..\root.txt", "C:/root.txt"),
            (r"C:\work", r"\root.txt", "C:/root.txt"),
            (r"C:\work", r"D:\root.txt", "D:/root.txt"),
            ("../base", "../../x", "../../x"),
            (
                r"\\server\share\dir",
                r"..\file.txt",
                "//server/share/file.txt",
            ),
            (r"\\server\share", "file.txt", "//server/share/file.txt"),
            (
                "//server/share/dir",
                "../file.txt",
                "//server/share/file.txt",
            ),
            (r"C:\work\proj", "C:a.txt", "C:/work/proj/a.txt"),
            (r"C:\work\proj", r"c:..\a.txt", "C:/work/a.txt"),
            (r"D:\other", "C:a.txt", "C:a.txt"),
            (r"D:\other", r"C:..\a.txt", "C:../a.txt"),
            ("", r"C:..\a.txt", "C:../a.txt"),
            ("/w", "///w/a.txt", "/w/a.txt"),
            ("", "///a/b/../..", "/"),
        ];
        for (cwd, input, expected) in cases {
            assert_eq!(
                FilePath::resolve(cwd, input).as_str(),
                expected,
                "cwd={cwd:?} input={input:?}"
            );
        }
        assert_eq!(
            FilePath::resolve("", r"\\server\share"),
            FilePath::resolve("", r"\\server\share\a\..")
        );
        assert_eq!(
            FilePath::resolve("", r"\\server\share\a.txt"),
            FilePath::resolve("", "//server/share/a.txt")
        );
        assert_eq!(FilePath::resolve("", "/").buffer_name(), "/");
        assert_eq!(
            FilePath::resolve("", r"\\server\share").buffer_name(),
            "//server/share/"
        );
        assert_eq!(FilePath::resolve("/w", "a.txt").buffer_name(), "a.txt");
        assert_eq!(
            FilePath::resolve("", "C:note.txt").buffer_name(),
            "note.txt"
        );
        assert_eq!(FilePath::resolve("", "C:..").buffer_name(), "C:..");
    }

    #[test]
    fn load_normalizes_eol_and_preserves_non_eol_bytes() {
        let cases: &[(&[u8], Eol, &[u8])] = &[
            (b"a\r\nb\r\n", Eol::Crlf, b"a\nb\n"),
            (b"a\r\nb\n", Eol::Lf, b"a\nb\n"),
            (b"a\rb", Eol::Lf, b"a\rb"),
            (b"\r\n", Eol::Crlf, b"\n"),
            (b"a\r\r\n", Eol::Crlf, b"a\r\n"),
            (b"", Eol::Lf, b""),
        ];
        for &(raw, expected_eol, expected_bytes) in cases {
            let (doc, eol) = EolStreamDecoder::new()
                .try_push_chunk(raw)
                .unwrap()
                .try_finish()
                .unwrap();
            assert_eq!(eol.unwrap_or(Eol::Lf), expected_eol, "raw={raw:?}");
            assert_eq!(doc, Doc::from_bytes(expected_bytes), "raw={raw:?}");
        }
    }

    #[test]
    fn pure_files_round_trip_through_load_and_encode() {
        const ALPHA: [u8; 4] = [b'\r', b'\n', b'a', 0xFF];
        for len in 0..=7u32 {
            for n in 0..4usize.pow(len) {
                let raw: Vec<u8> = (0..len).map(|i| ALPHA[(n / 4usize.pow(i)) % 4]).collect();
                let lf = memchr_iter(b'\n', &raw).count();
                let crlf = raw
                    .windows(2)
                    .filter(|w| w[0] == b'\r' && w[1] == b'\n')
                    .count();
                // Pure files (pure CRLF or pure LF) must round trip exactly.
                if crlf != 0 && crlf != lf {
                    continue;
                }
                let (doc, eol) = EolStreamDecoder::new()
                    .try_push_chunk(&raw)
                    .unwrap()
                    .try_finish()
                    .unwrap();
                let mut encoded = Vec::with_capacity(doc.total_bytes());
                let Ok(()) = encode_doc_eol::<core::convert::Infallible>(
                    &doc,
                    eol.unwrap_or(Eol::Lf),
                    |chunk| {
                        encoded.extend_from_slice(chunk);
                        Ok(())
                    },
                );
                assert_eq!(encoded, raw, "raw={raw:?}");
            }
        }
    }
}
