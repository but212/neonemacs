//! File I/O for the shell: reads, atomic saves, and disk state (§8, A2, A12).

use crate::core::effect::StatOutcome;
use crate::core::{
    DiskCheckpoint, DiskState, Doc, Eol, EolStreamDecoder, ReadOutcome, encode_doc_eol,
};
use registore::{SaveDestination, persist_checked};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

fn checkpoint_of(meta: &fs::Metadata) -> Option<DiskCheckpoint> {
    meta.modified()
        .ok()
        .map(|mtime| disk_checkpoint(mtime, meta.len()))
}

fn disk_checkpoint(mtime: std::time::SystemTime, size: u64) -> DiskCheckpoint {
    DiskCheckpoint {
        mtime: mtime
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default(),
        size,
    }
}

/// Reads a buffer baseline. Metadata errors other than `NotFound` leave it unknown.
/// Use [`inspect_disk`] for a save destination check.
#[must_use]
pub fn disk_state(path: &Path) -> DiskState {
    match fs::metadata(path) {
        Ok(meta) => checkpoint_of(&meta).map_or(DiskState::Unknown, DiskState::Known),
        Err(error) if error.kind() == io::ErrorKind::NotFound => DiskState::Missing,
        Err(_) => DiskState::Unknown,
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

/// Reads `path` in 64 KiB blocks directly into a `Doc` B-Tree without allocating a flat buffer.
/// Reports missing or oversized files without building a document.
///
/// # Errors
/// Returns `io::Error` if reading file metadata or blocks, or allocating the document, fails.
pub fn read_raw(path: &Path, max_size: u64) -> io::Result<ReadOutcome> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ReadOutcome::Missing),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    let len = meta.len();
    if len > max_size {
        return Ok(ReadOutcome::TooLarge { len, max_size });
    }
    let (doc, eol) = read_streamed(&mut file, len)?;
    Ok(ReadOutcome::Loaded {
        doc,
        checkpoint: checkpoint_of(&meta),
        eol,
    })
}

/// Streams `reader` in 64 KiB buffered chunks through a fallible accumulator `step`.
pub(crate) fn read_doc_chunks<B, E>(
    reader: impl Read,
    mut acc: B,
    mut step: impl FnMut(B, &[u8]) -> Result<B, E>,
) -> io::Result<B> {
    let mut reader = BufReader::with_capacity(64 * 1024, reader);
    loop {
        let buf = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Ok(acc);
        }
        let len = buf.len();
        acc = step(acc, buf).map_err(|_| io::ErrorKind::OutOfMemory)?;
        reader.consume(len);
    }
}

/// Streams at most `n` bytes in 64 KiB chunks into a fallibly allocated document.
fn read_streamed(file: &mut File, n: u64) -> io::Result<(Doc, Option<Eol>)> {
    let limited = Read::by_ref(file).take(n);
    read_doc_chunks(limited, EolStreamDecoder::new(), |d, chunk| {
        d.try_push_chunk(chunk)
    })?
    .try_finish()
    .map_err(|_| io::ErrorKind::OutOfMemory.into())
}

fn first_missing_dir(dir: &Path) -> Option<std::path::PathBuf> {
    if dir
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }

    let mut missing = None;
    let mut cur = Some(dir);
    while let Some(p) = cur.filter(|p| !p.as_os_str().is_empty()) {
        if fs::symlink_metadata(p).is_ok() {
            break;
        }
        missing = Some(p.to_path_buf());
        cur = p.parent();
    }
    missing
}

fn rollback_dirs(parent: &Path, root: &Path) {
    let mut cur = Some(parent);
    while let Some(dir) = cur {
        match fs::remove_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => break,
        }
        if dir == root {
            break;
        }
        cur = dir.parent();
    }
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

    let created_root = if !fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink())
        && let Some(parent) = path.parent().filter(|&p| !p.as_os_str().is_empty())
    {
        let root = first_missing_dir(parent);
        if let Err(err) = fs::create_dir_all(parent) {
            if let Some(root) = root.as_deref() {
                rollback_dirs(parent, root);
            }
            return Err(err);
        }
        root.map(|root| (parent, root))
    } else {
        None
    };

    let meta = match persist_checked(path, validate, |w| {
        encode_doc_eol(doc, eol, |chunk| w.write_all(chunk))
    }) {
        Ok(meta) => meta,
        Err(err) => {
            if let Some((parent, root)) = created_root {
                rollback_dirs(parent, &root);
            }
            return Err(err);
        }
    };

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
        assert_eq!(disk_state(&path), DiskState::Missing);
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
    fn read_doc_chunks_retries_on_interrupted() {
        struct FlakyReader {
            interrupted_once: bool,
            data: &'static [u8],
            pos: usize,
        }
        impl Read for FlakyReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if !self.interrupted_once {
                    self.interrupted_once = true;
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                let n = buf.len().min(self.data.len() - self.pos);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }

        let reader = FlakyReader {
            interrupted_once: false,
            data: b"hello",
            pos: 0,
        };
        let out = read_doc_chunks(
            reader,
            Vec::new(),
            |mut acc, chunk| -> Result<Vec<u8>, ()> {
                acc.extend_from_slice(chunk);
                Ok(acc)
            },
        )
        .unwrap();
        assert_eq!(out, b"hello");
    }

    #[test]
    fn save_doc_checked_rolls_back_only_newly_created_directories_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("existing");
        fs::create_dir(&existing).unwrap();
        let sentinel = existing.join("keep.txt");
        fs::write(&sentinel, b"keep").unwrap();

        let target = existing.join("a/b/new.txt");
        let err = save_doc_checked(&target, Eol::Lf, &Doc::from_bytes(b"data"), |_| {
            Err(io::Error::other("injected validation failure"))
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);

        assert!(!existing.join("a").exists());
        assert_eq!(fs::read(&sentinel).unwrap(), b"keep");
    }

    #[test]
    fn first_missing_dir_ignores_parent_dir_segments() {
        let dir = tempfile::tempdir().unwrap();
        let unnormalized = dir.path().join("a/../b");
        assert_eq!(first_missing_dir(&unnormalized), None);
    }

    #[test]
    fn save_doc_checked_preserves_committed_file_on_post_rename_failure() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a/b/new.txt");
        let calls = std::cell::Cell::new(0);

        let err = save_doc_checked(&target, Eol::Lf, &Doc::from_bytes(b"data"), |_| {
            let n = calls.replace(calls.get() + 1);
            if n == 2 {
                Err(io::Error::other("post-rename validation failure"))
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert_eq!(fs::read(&target).unwrap(), b"data");
    }

    #[test]
    fn save_doc_checked_preserves_non_empty_created_parent_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a/b/new.txt");
        let concurrent = dir.path().join("a/other.txt");

        let err = save_doc_checked(&target, Eol::Lf, &Doc::from_bytes(b"data"), |_| {
            fs::write(&concurrent, b"keep").unwrap();
            Err(io::Error::other("injected validation failure"))
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);

        assert!(!dir.path().join("a/b").exists());
        assert_eq!(fs::read(&concurrent).unwrap(), b"keep");
    }

    #[test]
    fn rollback_dirs_cleans_partial_prefix_when_leaf_was_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("existing");
        fs::create_dir(&existing).unwrap();
        let sentinel = existing.join("keep.txt");
        fs::write(&sentinel, b"keep").unwrap();

        let root = existing.join("a");
        fs::create_dir(&root).unwrap();
        let parent = root.join("b");
        rollback_dirs(&parent, &root);

        assert!(!root.exists());
        assert_eq!(fs::read(&sentinel).unwrap(), b"keep");
    }

    #[test]
    fn save_doc_checked_rolls_back_created_directories_across_cur_dir_segment() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("existing");
        fs::create_dir(&existing).unwrap();

        let target = existing.join("a").join(".").join("b").join("new.txt");
        let err = save_doc_checked(&target, Eol::Lf, &Doc::from_bytes(b"data"), |_| {
            Err(io::Error::other("injected validation failure"))
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);

        assert!(!existing.join("a").exists());
    }
}
