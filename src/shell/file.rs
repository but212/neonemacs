//! File I/O for the shell: reads, atomic saves, and disk state (§8, A2, A12).

use crate::core::effect::StatOutcome;
use crate::core::{
    DiskCheckpoint, Doc, DocBuilder, Eol, EolStreamDecoder, ReadOutcome, encode_doc_eol,
};
use registore::{SaveDestination, persist_checked, read_chunks};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

fn disk_checkpoint(mtime: std::time::SystemTime, size: u64) -> DiskCheckpoint {
    DiskCheckpoint {
        mtime: mtime
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default(),
        size,
    }
}

/// Inspects a save destination without treating metadata errors as absence.
#[must_use]
pub fn inspect_disk(path: &Path) -> StatOutcome {
    stat_outcome(fs::metadata(path))
}

fn stat_outcome(meta: io::Result<fs::Metadata>) -> StatOutcome {
    match meta {
        Ok(meta) => match meta.modified() {
            Ok(mtime) => StatOutcome::Present(disk_checkpoint(mtime, meta.len())),
            Err(error) => StatOutcome::Failed(error.to_string()),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => StatOutcome::Missing,
        Err(error) => StatOutcome::Failed(error.to_string()),
    }
}

/// Decodes a chunked stream into a normalized `Doc` and detected majority `Eol`.
pub(crate) fn decode_eol_stream(reader: impl Read) -> io::Result<(Doc, Option<Eol>)> {
    read_chunks(reader, EolStreamDecoder::new(), |d, chunk| {
        d.try_push_chunk(chunk)
            .map_err(|_| io::ErrorKind::OutOfMemory.into())
    })?
    .try_finish()
    .map_err(|_| io::ErrorKind::OutOfMemory.into())
}

/// Decodes a chunked stream directly into a `Doc` without EOL normalization.
pub(crate) fn decode_raw_stream(reader: impl Read) -> io::Result<Doc> {
    read_chunks(reader, DocBuilder::new(), |b, chunk| {
        b.try_push_bytes(chunk)
            .map_err(|_| io::ErrorKind::OutOfMemory.into())
    })?
    .try_finish()
    .map_err(|_| io::ErrorKind::OutOfMemory.into())
}

/// Reads `path` in 64 KiB blocks directly into a `Doc` B-Tree without allocating a flat buffer.
/// Reports missing or oversized files without building a document.
///
/// # Errors
/// Returns `io::Error` if reading file metadata or blocks, or allocating the document, fails.
pub fn read_raw(path: &Path, max_size: u64) -> io::Result<ReadOutcome> {
    let limit = if max_size == 0 { u64::MAX } else { max_size };
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ReadOutcome::Missing),
        Err(e) => return Err(e),
    };
    let metadata = file.metadata()?;
    let len = metadata.len();
    if len > limit {
        return Ok(ReadOutcome::TooLarge {
            len,
            max_size: limit,
        });
    }
    let (doc, eol) = decode_eol_stream(file.take(len))?;
    let checkpoint = metadata
        .modified()
        .ok()
        .map(|mtime| disk_checkpoint(mtime, len));
    Ok(ReadOutcome::Loaded {
        doc,
        checkpoint,
        eol,
    })
}

/// Streams `doc` slices to `path` atomically, encoding line endings according to `eol`.
/// Symlinks are followed; permissions are kept (A2).
///
/// # Errors
/// Returns `io::Error` if canonicalization or atomic file writing fails, or if
/// LF encoding would cause reopening the file to drop a literal CR from the document.
/// Also returns an error if replacement succeeded but the resulting metadata is unavailable.
pub fn save_doc_checked(
    path: &Path,
    eol: Eol,
    doc: &Doc,
    validate: impl Fn(SaveDestination<'_>) -> io::Result<()>,
) -> io::Result<DiskCheckpoint> {
    if eol == Eol::Lf {
        let mut trailing_cr = false;
        encode_doc_eol(doc, eol, |chunk| {
            if let Some(&last) = chunk.last() {
                if (trailing_cr && chunk[0] == b'\n')
                    || chunk.windows(2).any(|pair| pair == b"\r\n")
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "LF loses CR; M-x toggle-eol (exit view-mode)",
                    ));
                }
                trailing_cr = last == b'\r';
            }
            Ok(())
        })?;
    }

    let meta = persist_checked(path, validate, |w| {
        encode_doc_eol(doc, eol, |chunk| w.write_all(chunk))
    })?;

    let missing_metadata = || {
        io::Error::other(format!(
            "wrote {}, but disk metadata is unavailable",
            path.display()
        ))
    };
    let meta = meta.ok_or_else(missing_metadata)?;
    let mtime = meta.modified().map_err(|_| missing_metadata())?;
    Ok(disk_checkpoint(mtime.into_std(), meta.len()))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;

    #[test]
    fn disk_inspection_distinguishes_absence_from_failure() {
        assert_eq!(
            stat_outcome(Err(io::ErrorKind::NotFound.into())),
            StatOutcome::Missing
        );
        assert!(matches!(
            stat_outcome(Err(io::ErrorKind::PermissionDenied.into())),
            StatOutcome::Failed(_)
        ));
    }

    #[test]
    fn roundtrip_exact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        let bytes = [b'\r', b'a', 0xE9, 0xC0, 0xAF, 0xE4, 0xB8, b'\n', b'\r'];
        fs::write(&path, bytes).unwrap();

        let ReadOutcome::Loaded { doc, eol, .. } = read_raw(&path, 1 << 20).unwrap() else {
            panic!("expected loaded file");
        };
        assert_eq!(doc, Doc::from_bytes(&bytes));
        save_doc_checked(&path, eol.unwrap_or(Eol::Lf), &doc, |_| Ok(())).unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn lossy_lf_save_leaves_original_file_for_crlf_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed.txt");
        let bytes = b"\r\r\n\n";
        fs::write(&path, bytes).unwrap();
        let ReadOutcome::Loaded { doc, eol, .. } = read_raw(&path, 64).unwrap() else {
            panic!("expected loaded file");
        };
        assert_eq!(eol, Some(Eol::Lf));
        assert_eq!(doc, Doc::from_bytes(b"\r\n\n"));
        let err = save_doc_checked(&path, Eol::Lf, &doc, |_| Ok(())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&path).unwrap(), bytes);

        save_doc_checked(&path, Eol::Crlf, &doc, |_| Ok(())).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"\r\r\n\r\n");
        let ReadOutcome::Loaded { doc: reopened, .. } = read_raw(&path, 64).unwrap() else {
            panic!("expected loaded file");
        };
        assert_eq!(reopened, doc);
    }

    #[test]
    fn lossy_lf_save_across_slices_does_not_create_destination() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.txt");
        let split = crate::core::MAX_SLICE_BYTES;
        let mut bytes = vec![b'a'; split - 1];
        bytes.extend_from_slice(b"\r\n");
        let doc = Doc::from_bytes(&bytes);
        let first = doc
            .try_for_each_slice(0..bytes.len(), |chunk| {
                core::ops::ControlFlow::Break(chunk.len())
            })
            .unwrap();
        assert_eq!(first, core::ops::ControlFlow::Break(split));

        let err = save_doc_checked(&path, Eol::Lf, &doc, |_| Ok(())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!path.exists());
    }

    #[test]
    fn oversized_file_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.txt");
        fs::write(&path, b"0123456789").unwrap();

        assert_eq!(
            read_raw(&path, 4).unwrap(),
            ReadOutcome::TooLarge {
                len: 10,
                max_size: 4
            },
        );
    }

    #[test]
    fn empty_file_is_loaded_and_not_reported_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.txt");
        assert_eq!(read_raw(&path, 0).unwrap(), ReadOutcome::Missing);
        assert_eq!(inspect_disk(&path), StatOutcome::Missing);
        fs::write(&path, b"").unwrap();
        assert!(matches!(
            read_raw(&path, 0).unwrap(),
            ReadOutcome::Loaded { doc, eol: None, .. } if doc == Doc::default()
        ));
    }

    #[test]
    fn save_leaves_no_temp_file_and_reports_disk_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        let state = save_doc_checked(&path, Eol::Lf, &Doc::from_bytes(b"hi"), |_| Ok(())).unwrap();
        assert_eq!(state.size, 2);
        assert_eq!(inspect_disk(&path), StatOutcome::Present(state));
        let ReadOutcome::Loaded { checkpoint, .. } = read_raw(&path, 2).unwrap() else {
            panic!("expected loaded file");
        };
        assert_eq!(checkpoint, Some(state));
        let names: Vec<OsString> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec!["f.txt"]);
    }

    #[test]
    fn read_raw_preserves_multibyte_utf8_straddling_64k_boundary() {
        use crate::core::Unit;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("utf8_64k.txt");
        let mut bytes = vec![b'a'; 65_535];
        bytes.extend_from_slice("é".as_bytes()); // bytes 65535..65537 straddle 65536
        bytes.resize(131_070, b'b');
        bytes.extend_from_slice("가".as_bytes()); // bytes 131070..131073 straddle 131072
        fs::write(&path, &bytes).unwrap();

        let ReadOutcome::Loaded { doc, .. } = read_raw(&path, 1 << 20).unwrap() else {
            panic!("expected loaded file");
        };
        assert_eq!(doc, Doc::from_bytes(&bytes));
        assert_eq!(doc.decode_at(65_535), Some((Unit::Char('é'), 2)));
        assert!(!doc.is_boundary(65_536));
        assert_eq!(doc.decode_at(131_070), Some((Unit::Char('가'), 3)));
        assert!(!doc.is_boundary(131_071));
        assert!(!doc.is_boundary(131_072));
    }

    #[test]
    fn read_raw_reads_file_at_exact_max_size_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("exact.txt");
        fs::write(&path, b"0123456789").unwrap();

        let ReadOutcome::Loaded {
            doc, checkpoint, ..
        } = read_raw(&path, 10).unwrap()
        else {
            panic!("expected loaded file");
        };
        assert!(matches!(checkpoint, Some(DiskCheckpoint { size: 10, .. })));
        assert_eq!(doc, Doc::from_bytes(b"0123456789"));
    }

    #[test]
    fn read_raw_treats_zero_max_size_as_unlimited() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unlimited.txt");
        fs::write(&path, b"hello").unwrap();

        let ReadOutcome::Loaded { doc, .. } = read_raw(&path, 0).unwrap() else {
            panic!("expected loaded file when max_size == 0");
        };
        assert_eq!(doc, Doc::from_bytes(b"hello"));
    }
}
