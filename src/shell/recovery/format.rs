//! Pure `.rec` crash-recovery format, naming, and size-validation logic.

use crate::core::{BufferId, Doc, Eol};
use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::Path;

pub const REC_MAGIC: &[u8; 8] = b"NEONREC1";
pub(super) const REC_EXTENSION: &str = "rec";
pub const REC_HEADER_PREFIX_LEN: usize = REC_MAGIC.len() + 4;
pub const MAX_RECOVERY_HEADER_BYTES: usize = 64 * 1024;
// Independent of max-file-size: a buffer can grow after opening, and CRLF expands on disk.
pub const MAX_RECOVERY_BODY_BYTES: u64 = 1 << 30;

/// Snapshot of a single modified buffer sent to the background recovery worker (`I-40`).
#[derive(Debug, Clone)]
pub struct RecoverySnapshot {
    pub buffer_id: BufferId,
    pub path: Option<String>,
    pub name: String,
    pub doc: Doc,
    pub eol: Eol,
}

/// Parsed metadata from a `.rec` recovery file header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryMeta {
    pub pid: u32,
    pub buffer_id: BufferId,
    pub eol: Eol,
    pub timestamp_secs: u64,
    pub name: String,
    pub path: Option<String>,
}

fn invalid_data(msg: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// Computes the per-instance, per-buffer recovery file name (`<pid>-<id>-<hash>.rec`).
#[must_use]
pub fn recovery_file_name(pid: u32, buffer_id: BufferId, path: Option<&str>) -> String {
    format!(
        "{pid}-{}-{:016x}.{REC_EXTENSION}",
        buffer_id.0,
        fnv1a_64(path)
    )
}

/// Returns whether `path` has the `.rec` recovery snapshot extension.
#[must_use]
pub(super) fn is_recovery_file_name(path: &Path) -> bool {
    path.extension() == Some(OsStr::new(REC_EXTENSION))
}

/// Returns whether `name` matches `<pid>-*.rec` for `pid_prefix` (`"{pid}-"`).
#[must_use]
pub(super) fn is_pid_recovery_file_name(name: &OsStr, pid_prefix: &str) -> bool {
    name.to_string_lossy().starts_with(pid_prefix) && is_recovery_file_name(Path::new(name))
}

#[must_use]
pub const fn fnv1a_64(path: Option<&str>) -> u64 {
    let Some(s) = path else {
        return 0;
    };
    let bytes = s.as_bytes();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        i += 1;
    }
    hash
}

fn escape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

fn unescape_field(s: &str) -> io::Result<String> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            _ => return Err(invalid_data("invalid escape in recovery header")),
        }
    }
    Ok(out)
}

/// Encodes a `.rec` header (magic + length + metadata lines) for `snap`.
///
/// # Errors
/// Returns `io::ErrorKind::InvalidData` if the serialized metadata exceeds
/// `MAX_RECOVERY_HEADER_BYTES`.
pub fn encode_header(
    pid: u32,
    snap: &RecoverySnapshot,
    timestamp_secs: u64,
) -> io::Result<Vec<u8>> {
    let eol = match snap.eol {
        Eol::Lf => "lf",
        Eol::Crlf => "crlf",
    };
    let mut meta = format!(
        "pid={pid}\nbuffer_id={}\neol={eol}\ntimestamp={timestamp_secs}\nname={}\n",
        snap.buffer_id.0,
        escape_field(&snap.name)
    );
    if let Some(path) = &snap.path {
        meta.push_str("path=");
        meta.push_str(&escape_field(path));
        meta.push('\n');
    }

    let meta_bytes = meta.as_bytes();
    if meta_bytes.len() > MAX_RECOVERY_HEADER_BYTES {
        return Err(invalid_data("recovery header exceeds size limit"));
    }
    let len = u32::try_from(meta_bytes.len()).expect("the header size limit fits in u32");
    let mut out = Vec::with_capacity(REC_HEADER_PREFIX_LEN + meta_bytes.len());
    out.extend_from_slice(REC_MAGIC);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(meta_bytes);
    Ok(out)
}

/// Validates the 12-byte `.rec` header prefix (magic + little-endian length) and returns the
/// header payload length in bytes.
///
/// # Errors
/// Returns `io::ErrorKind::InvalidData` if the magic is invalid or the header exceeds
/// `MAX_RECOVERY_HEADER_BYTES`.
pub fn parse_header_prefix(prefix: &[u8; REC_HEADER_PREFIX_LEN]) -> io::Result<usize> {
    let (magic, len_bytes) = prefix.split_at(REC_MAGIC.len());
    if magic != REC_MAGIC {
        return Err(invalid_data("invalid recovery file magic"));
    }
    let header_len =
        u32::from_le_bytes(len_bytes.try_into().expect("4-byte header length")) as usize;
    if header_len > MAX_RECOVERY_HEADER_BYTES {
        return Err(invalid_data("recovery header exceeds size limit"));
    }
    Ok(header_len)
}

/// Parses the UTF-8 key-value payload of a `.rec` header.
///
/// # Errors
/// Returns `io::ErrorKind::InvalidData` if the payload is non-UTF-8, malformed, or missing
/// required fields.
pub fn parse_recovery_header(header_bytes: &[u8]) -> io::Result<RecoveryMeta> {
    let header_str =
        core::str::from_utf8(header_bytes).map_err(|_| invalid_data("non-utf8 recovery header"))?;

    let mut pid = None;
    let mut buffer_id = None;
    let mut eol = None;
    let mut timestamp_secs = None;
    let mut name = None;
    let mut path = None;

    for line in header_str.lines() {
        let Some((k, v)) = line.split_once('=') else {
            return Err(invalid_data("malformed recovery header line"));
        };
        match k {
            "pid" => pid = v.parse::<u32>().ok(),
            "buffer_id" => buffer_id = v.parse::<u32>().ok().map(BufferId),
            "eol" => {
                eol = match v {
                    "lf" => Some(Eol::Lf),
                    "crlf" => Some(Eol::Crlf),
                    _ => None,
                };
            }
            "timestamp" => timestamp_secs = v.parse::<u64>().ok(),
            "name" => name = Some(unescape_field(v)?),
            "path" => path = Some(unescape_field(v)?),
            _ => {}
        }
    }

    Ok(RecoveryMeta {
        pid: pid.ok_or_else(|| invalid_data("missing pid"))?,
        buffer_id: buffer_id.ok_or_else(|| invalid_data("missing buffer_id"))?,
        eol: eol.ok_or_else(|| invalid_data("missing eol"))?,
        timestamp_secs: timestamp_secs.ok_or_else(|| invalid_data("missing timestamp"))?,
        name: name.ok_or_else(|| invalid_data("missing name"))?,
        path,
    })
}

/// Validates that `bytes` does not exceed `max`.
///
/// # Errors
/// Returns `io::ErrorKind::InvalidData` when `bytes > max`.
pub fn check_body_size(bytes: u64, max: u64) -> io::Result<()> {
    if bytes > max {
        return Err(invalid_data(format!("recovery body exceeds {max} bytes")));
    }
    Ok(())
}

/// Computes the on-disk encoded body length in bytes for `snap` (accounting for CRLF expansion).
#[must_use]
pub fn encoded_body_len(snap: &RecoverySnapshot) -> u64 {
    let lf_count = if snap.eol == Eol::Crlf {
        snap.doc.total_lines() - 1
    } else {
        0
    };
    (snap.doc.total_bytes() as u64).saturating_add(lf_count as u64)
}

/// Reads and validates a `.rec` header from `reader`, returning metadata and total header byte length.
///
/// # Errors
/// Returns `io::ErrorKind::UnexpectedEof` if truncated, `io::ErrorKind::OutOfMemory` if the
/// header buffer cannot be allocated, or `io::ErrorKind::InvalidData` if malformed.
pub fn read_recovery_header(reader: &mut impl Read) -> io::Result<(RecoveryMeta, u64)> {
    let mut prefix = [0; REC_HEADER_PREFIX_LEN];
    reader.read_exact(&mut prefix)?;
    let header_len = parse_header_prefix(&prefix)?;
    let mut header_bytes = Vec::new();
    header_bytes
        .try_reserve_exact(header_len)
        .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
    header_bytes.resize(header_len, 0);
    reader.read_exact(&mut header_bytes)?;
    let meta = parse_recovery_header(&header_bytes)?;
    Ok((meta, (REC_HEADER_PREFIX_LEN + header_len) as u64))
}

/// Parses a `.rec` recovery file slice into its metadata header and raw encoded body slice.
///
/// # Errors
/// Returns `io::ErrorKind::UnexpectedEof` if truncated, or `io::ErrorKind::InvalidData` if the
/// magic, header length, or fields are malformed.
#[doc(hidden)]
pub fn parse_recovery_file(bytes: &[u8]) -> io::Result<(RecoveryMeta, &[u8])> {
    let (meta, header_len) = read_recovery_header(&mut io::Cursor::new(bytes))?;
    Ok((
        meta,
        &bytes[usize::try_from(header_len).unwrap_or(bytes.len())..],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv1a_64_and_escape_cr_and_short_header_roundtrip() {
        assert_eq!(fnv1a_64(None), 0);
        assert_eq!(fnv1a_64(Some("a")), 0xaf63_dc4c_8601_ec8c);
        assert_ne!(fnv1a_64(Some("ab")), fnv1a_64(Some("ba")));

        let snap = RecoverySnapshot {
            buffer_id: BufferId(9),
            path: Some("dir\rname\\file\n.txt".to_owned()),
            name: "my\rname".to_owned(),
            doc: Doc::from_bytes(b"body"),
            eol: Eol::Lf,
        };
        let mut raw = encode_header(777, &snap, 12345).unwrap();
        raw.extend_from_slice(b"body");
        let (meta, body) = parse_recovery_file(&raw).unwrap();
        assert_eq!(meta.pid, 777);
        assert_eq!(meta.buffer_id, BufferId(9));
        assert_eq!(meta.eol, Eol::Lf);
        assert_eq!(meta.timestamp_secs, 12345);
        assert_eq!(meta.name, "my\rname");
        assert_eq!(meta.path.as_deref(), Some("dir\rname\\file\n.txt"));
        assert_eq!(body, b"body");

        for short in [&b"NEONREC1"[..], &b"NEONREC1\x01\x00\x00"[..]] {
            assert_eq!(
                parse_recovery_file(short).unwrap_err().kind(),
                io::ErrorKind::UnexpectedEof
            );
        }
    }

    #[test]
    fn slice_parser_and_encoder_reject_oversized_header() {
        let mut bytes = REC_MAGIC.to_vec();
        let len = u32::try_from(MAX_RECOVERY_HEADER_BYTES + 1).unwrap();
        bytes.extend_from_slice(&len.to_le_bytes());
        let err = parse_recovery_file(&bytes).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), "recovery header exceeds size limit");

        let snap = RecoverySnapshot {
            buffer_id: BufferId(1),
            path: None,
            name: "a".repeat(MAX_RECOVERY_HEADER_BYTES),
            doc: Doc::default(),
            eol: Eol::Lf,
        };
        let err = encode_header(1, &snap, 0).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), "recovery header exceeds size limit");
    }

    #[test]
    fn encoded_body_len_accounts_for_crlf_and_check_body_size_enforces_limit() {
        let snap = RecoverySnapshot {
            buffer_id: BufferId(1),
            path: Some("note.txt".to_owned()),
            name: "note.txt".to_owned(),
            doc: Doc::from_bytes(b"edited\n"),
            eol: Eol::Crlf,
        };
        assert_eq!(encoded_body_len(&snap), 8);
        assert!(check_body_size(8, 8).is_ok());
        assert_eq!(
            check_body_size(9, 8).unwrap_err().to_string(),
            "recovery body exceeds 8 bytes"
        );
    }

    #[test]
    fn recovery_file_name_predicates_match_expected_names() {
        assert!(is_recovery_file_name(Path::new("10-1-00.rec")));
        assert!(!is_recovery_file_name(Path::new("10-1-00.txt")));
        assert!(!is_recovery_file_name(Path::new(".rec")));

        assert!(is_pid_recovery_file_name(
            OsStr::new("777-1-00.rec"),
            "777-"
        ));
        assert!(!is_pid_recovery_file_name(
            OsStr::new("777-1-00.txt"),
            "777-"
        ));
        assert!(!is_pid_recovery_file_name(
            OsStr::new("778-1-00.rec"),
            "777-"
        ));
    }
}
