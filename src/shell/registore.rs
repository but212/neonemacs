//! Registore: Zero-Overhead Single-Pass Atomic Persistence (`1x` sequential write).

use crate::core::{Doc, Eol, encode_doc_eol};
use cap_fs_ext::MetadataExt;
#[cfg(not(target_os = "linux"))]
use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use std::fs::{File, Permissions};
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static UNIQUE_NAME_SEQ: AtomicU64 = AtomicU64::new(1);

/// Opens a parent directory handle, using `O_PATH | O_DIRECTORY | O_CLOEXEC` on Linux so
/// `musl` targets do not hit `cap_std::fs::Dir::open_ambient_dir` failures.
fn open_ambient_dir(path: &Path) -> io::Result<Dir> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{Mode, OFlags, open};
        let fd = open(
            path,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Dir::from_std_file(File::from(fd)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Dir::open_ambient_dir(path, ambient_authority())
    }
}

pub(crate) fn non_empty_parent(path: &Path) -> Option<&Path> {
    path.parent().map(|p| {
        if p.as_os_str().is_empty() {
            Path::new(".")
        } else {
            p
        }
    })
}

pub(crate) fn meta_id(metadata: &cap_std::fs::Metadata) -> [u64; 2] {
    [metadata.dev(), metadata.ino()]
}

pub(crate) fn dir_id(dir: &Dir) -> io::Result<[u64; 2]> {
    Ok(meta_id(&dir.dir_metadata()?))
}

pub(crate) fn retry_unique_name<T>(
    mut make_name: impl FnMut(u32, u64) -> String,
    mut try_create: impl FnMut(&str) -> io::Result<T>,
) -> io::Result<(String, T)> {
    let pid = std::process::id();
    let mut attempts = 0usize;
    loop {
        let seq = UNIQUE_NAME_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = make_name(pid, seq);
        match try_create(&candidate) {
            Ok(val) => return Ok((candidate, val)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempts < 64 => {
                attempts += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Single-pass atomic persistence with explicit line-ending encoding and optional permissions.
pub(crate) fn persist_with(
    path: &Path,
    doc: &Doc,
    eol: Eol,
    permissions: Option<Permissions>,
) -> io::Result<()> {
    let parent = non_empty_parent(path)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "target directory is missing"))?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "target directory is missing"))?;
    let directory = open_ambient_dir(parent)?;
    persist(
        &directory,
        Path::new(name),
        &[],
        doc,
        eol,
        permissions,
        Some(parent),
    )
}

fn check_visited_parent(path: &Path, expected: [u64; 2]) -> io::Result<()> {
    let dir = open_ambient_dir(path)?;
    if dir_id(&dir)? != expected {
        return Err(io::Error::other("save directory changed"));
    }
    Ok(())
}

fn create_temp(dir: &Dir, name: &str, _permissions: Option<&Permissions>) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(perms) = _permissions {
        use cap_std::fs::OpenOptionsExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        opts.mode(perms.mode());
    }
    dir.open_with(name, &opts).map(cap_std::fs::File::into_std)
}

fn remove_temp(dir: &Dir, name: &str) {
    // Windows refuses to remove a temp file with FILE_ATTRIBUTE_READONLY set.
    #[cfg(windows)]
    #[allow(clippy::permissions_set_readonly_false)]
    if let Ok(meta) = dir.symlink_metadata(name)
        && meta.is_file()
        && meta.permissions().readonly()
    {
        let mut perms = meta.permissions();
        perms.set_readonly(false);
        let _ = dir.set_permissions(name, perms);
    }
    let _ = dir.remove_file(name);
}

pub(crate) fn persist(
    parent: &Dir,
    name: &Path,
    header: &[u8],
    doc: &Doc,
    eol: Eol,
    permissions: Option<Permissions>,
    visited_parent: Option<&Path>,
) -> io::Result<()> {
    debug_assert_eq!(name.file_name().map(Path::new), Some(name));
    let (tmp_path, file) = retry_unique_name(
        |pid, seq| format!(".{}.{pid}_{seq}.tmp", name.to_string_lossy()),
        |candidate| create_temp(parent, candidate, permissions.as_ref()),
    )?;
    let mut w = BufWriter::with_capacity(64 * 1024, file);

    let result = (|| -> io::Result<()> {
        if !header.is_empty() {
            w.write_all(header)?;
        }
        encode_doc_eol(doc, eol, |chunk| w.write_all(chunk))?;

        w.flush()?;
        w.get_ref().sync_data()?;
        if let Some(perms) = permissions {
            let _ = w.get_ref().set_permissions(perms);
        }
        drop(w);

        let visited = if let Some(path) = visited_parent {
            let expected = dir_id(parent)?;
            check_visited_parent(path, expected)?;
            Some((path, expected))
        } else {
            None
        };
        parent.rename(&tmp_path, parent, name)?;
        if let Some((path, expected)) = visited {
            check_visited_parent(path, expected)?;
        }

        if let Ok(dir) = parent.open(".") {
            let _ = dir.sync_all();
        }
        Ok(())
    })();

    if result.is_err() {
        remove_temp(parent, &tmp_path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, DirEntry};

    #[test]
    fn persist_with_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        let payload = "hello\nregistore\n".repeat(1024);
        let doc = Doc::from_bytes(payload.as_bytes());

        persist_with(&path, &doc, Eol::Lf, None).unwrap();
        let leftover_tmps: Vec<DirEntry> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover_tmps.is_empty());

        let loaded = Doc::from_bytes(&fs::read(&path).unwrap());
        assert_eq!(loaded, doc);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn visited_save_works_with_write_and_search_but_no_directory_read() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("note.txt");
        fs::write(&target, b"old").unwrap();
        fs::set_permissions(dir.path(), Permissions::from_mode(0o300)).unwrap();
        let result = persist_with(&target, &Doc::from_bytes(b"new"), Eol::Lf, None);
        fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
        result.unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn missing_parent_directory_returns_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("no_such_dir").join("file.txt");
        let doc = Doc::from_bytes(b"abc");
        let err = persist_with(&path, &doc, Eol::Lf, None).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn failed_rename_preserves_target_and_cleans_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let target_dir = dir.path().join("is_a_dir");
        fs::create_dir(&target_dir).unwrap();

        let doc = Doc::from_bytes(b"should not survive");
        let err = persist_with(&target_dir, &doc, Eol::Lf, None).unwrap_err();
        assert_ne!(err.kind(), io::ErrorKind::NotFound);
        let leftover_tmps: Vec<DirEntry> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover_tmps.is_empty());
        assert!(target_dir.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn visited_save_fails_and_cleans_temp_when_parent_moves_before_commit() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("project");
        let moved = dir.path().join("moved");
        fs::create_dir(&original).unwrap();
        let path = original.join("note.txt");
        fs::write(&path, b"old").unwrap();
        let parent = open_ambient_dir(&original).unwrap();
        fs::rename(&original, &moved).unwrap();
        fs::create_dir(&original).unwrap();
        fs::write(&path, b"other").unwrap();
        let result = persist(
            &parent,
            Path::new("note.txt"),
            &[],
            &Doc::from_bytes(b"new"),
            Eol::Lf,
            None,
            Some(&original),
        );
        assert_eq!(result.unwrap_err().to_string(), "save directory changed");
        assert_eq!(fs::read(&path).unwrap(), b"other");
        assert_eq!(fs::read(moved.join("note.txt")).unwrap(), b"old");
        assert_eq!(fs::read_dir(&moved).unwrap().count(), 1);
    }

    #[test]
    fn skips_stale_tmp_file_on_seq_collision() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        let pid = std::process::id();
        let base_seq = UNIQUE_NAME_SEQ.load(Ordering::Relaxed);
        for seq in base_seq..base_seq + 8 {
            let stale_tmp = dir.path().join(format!(".note.txt.{pid}_{seq}.tmp"));
            fs::write(&stale_tmp, b"stale orphan bytes").unwrap();
        }

        let doc = Doc::from_bytes(b"fresh content\n");
        persist_with(&path, &doc, Eol::Lf, None).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"fresh content\n");
        let first_stale = dir.path().join(format!(".note.txt.{pid}_{base_seq}.tmp"));
        assert_eq!(fs::read(&first_stale).unwrap(), b"stale orphan bytes");
    }

    #[test]
    fn persist_with_header_writes_prefix_before_body() {
        let dir = tempfile::tempdir().unwrap();
        let parent = open_ambient_dir(dir.path()).unwrap();
        let name = Path::new("rec.bin");
        let doc = Doc::from_bytes(b"line1\nline2");

        persist(&parent, name, b"HDR\x01", &doc, Eol::Crlf, None, None).unwrap();
        assert_eq!(
            fs::read(dir.path().join(name)).unwrap(),
            b"HDR\x01line1\r\nline2"
        );
    }

    #[cfg(windows)]
    #[test]
    fn failed_persist_over_readonly_target_does_not_leak_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("readonly.txt");
        fs::write(&target, b"locked").unwrap();
        let mut perms = fs::metadata(&target).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&target, perms.clone()).unwrap();

        let doc = Doc::from_bytes(b"overwrite");
        let err = persist_with(&target, &doc, Eol::Lf, Some(perms)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        let leftover_tmps: Vec<DirEntry> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "leaked tmp files: {leftover_tmps:?}"
        );

        // Clear `FILE_ATTRIBUTE_READONLY` so `TempDir` cleanup can delete the test fixture on Windows.
        #[allow(clippy::permissions_set_readonly_false)]
        {
            let mut cleanup = fs::metadata(&target).unwrap().permissions();
            cleanup.set_readonly(false);
            fs::set_permissions(&target, cleanup).unwrap();
        }
    }
}
