//! Buffer backing, and the buffer that a file read produces. Pure: the bytes come from the shell.

use crate::Doc;
use crate::eol::Eol;
use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskState {
    Known { mtime: Duration, size: u64 },
    Unknown,
}

/// The absolute path of a file. `resolve` is its only constructor, so two buffers visiting the
/// same file hold equal values (I-37).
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

fn push_segments<'a>(mut segments: Vec<&'a str>, rest: &'a str, anchored: bool) -> Vec<&'a str> {
    for seg in rest.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                if segments.last().is_some_and(|&s| s != "..") {
                    segments.pop();
                } else if !anchored {
                    segments.push("..");
                }
            }
            s => segments.push(s),
        }
    }
    segments
}

impl FilePath {
    /// Joins `input` onto `cwd` and folds the result lexically: `.` is dropped and `..` removes the
    /// component before it. A relative path keeps the `..` it cannot fold. No link is followed, so
    /// the function is pure (I-14).
    #[must_use]
    pub fn resolve(cwd: &str, input: &str) -> Self {
        let (cwd_prefix, cwd_root, cwd_rest) = split_prefix(cwd);
        let (in_prefix, in_root, in_rest) = split_prefix(input);

        let (prefix, has_root, combined_first, combined_second) = if !in_prefix.is_empty() {
            if !in_root && in_prefix.eq_ignore_ascii_case(cwd_prefix) {
                (cwd_prefix, cwd_root, cwd_rest, in_rest)
            } else {
                (in_prefix, in_root, in_rest, "")
            }
        } else if in_root {
            (cwd_prefix, true, in_rest, "")
        } else {
            (cwd_prefix, cwd_root, cwd_rest, in_rest)
        };

        let segments = push_segments(Vec::new(), combined_first, has_root);
        let segments = push_segments(segments, combined_second, has_root);

        let mut out = prefix.replace('\\', "/");
        if has_root {
            out.push('/');
        }
        out.push_str(&segments.join("/"));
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
        rest.rsplit(['/', '\\'])
            .find(|s| !s.is_empty())
            .filter(|&s| s != "." && s != "..")
            .unwrap_or(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOutcome {
    Missing,
    Loaded {
        doc: Doc,
        disk: DiskState,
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
    pub const fn file(path: FilePath, disk: DiskState) -> Self {
        Self::File { path, disk }
    }

    /// The backing of the `*scratch*` buffer. Only the buffer pool and `switch-to-buffer` make it,
    /// and only for a buffer named `*scratch*` (I-42).
    #[must_use]
    pub(crate) const fn scratch() -> Self {
        Self::Scratch {}
    }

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

    #[must_use]
    pub fn with_disk(self, disk: DiskState) -> Self {
        match self {
            Self::File { path, .. } => Self::File { path, disk },
            other @ (Self::None | Self::Scratch { .. }) => other,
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
        pub fn from_bytes(disk: DiskState, raw: &[u8]) -> Self {
            let (doc, eol) = EolStreamDecoder::new()
                .try_push_chunk(raw)
                .unwrap()
                .try_finish()
                .unwrap();
            Self::Loaded { doc, disk, eol }
        }
    }

    #[test]
    fn scratch_backing_has_no_file() {
        let b = Backing::scratch();
        assert!(b.is_scratch());
        assert_eq!(b.path(), None);
        assert_eq!(b.disk(), DiskState::Unknown);
        assert_eq!(b.clone().with_disk(DiskState::Unknown), b);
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
