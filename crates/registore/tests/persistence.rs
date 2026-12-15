use cap_std::{ambient_authority, fs::Dir};
use registore::{BoundedRead, ParentPolicy, persist, persist_checked, read_bounded, read_chunks};
use std::ffi::OsStr;
use std::fs::{self, DirEntry};
use std::io;

#[test]
fn persist_checked_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note.txt");
    let payload = "hello\nregistore\n".repeat(1024);

    persist_checked(
        &path,
        ParentPolicy::RequireExisting,
        |_| Ok(()),
        |w| w.write_all(payload.as_bytes()),
    )
    .unwrap();
    let leftover_tmps: Vec<DirEntry> = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftover_tmps.is_empty());
    assert_eq!(fs::read(&path).unwrap(), payload.as_bytes());
}

#[cfg(windows)]
#[test]
fn persist_checked_preserves_the_existing_windows_basename() {
    for alias in ["note.txt", "Note.txt."] {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("Note.txt");
        fs::write(&target, b"old").unwrap();
        let requested = dir.path().join(alias);
        assert_eq!(
            fs::canonicalize(&requested).unwrap(),
            fs::canonicalize(&target).unwrap()
        );

        let result = persist_checked(
            &requested,
            ParentPolicy::RequireExisting,
            |_| Ok(()),
            |w| w.write_all(b"new"),
        );
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            result
                .map(|meta| meta.unwrap().len())
                .map_err(|e| e.to_string()),
            Ok(3),
            "{alias}: {names:?}"
        );
        assert_eq!(names, [OsStr::new("Note.txt")], "{alias}");
        assert_eq!(fs::read(target).unwrap(), b"new");
    }
}

#[cfg(windows)]
#[test]
fn persist_checked_normalizes_a_missing_win32_basename() {
    use registore::DestinationMatch;

    for alias in ["New.txt.", "New.txt . "] {
        let dir = tempfile::tempdir().unwrap();
        let normal = dir.path().join("New.txt");
        let path = dir.path().join(alias);
        let canceled = persist_checked(
            &path,
            ParentPolicy::RequireExisting,
            |destination| match destination.compare_path(&normal)? {
                DestinationMatch::Same => Err(io::Error::other("destination is visited")),
                _ => Ok(()),
            },
            |_| panic!("a visited alias must be rejected before staging"),
        );
        assert_eq!(canceled.unwrap_err().to_string(), "destination is visited");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);

        let meta = persist_checked(
            &path,
            ParentPolicy::RequireExisting,
            |_| Ok(()),
            |w| w.write_all(b"new"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(meta.len(), 3);
        assert_eq!(fs::read(&normal).unwrap(), b"new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[cfg(windows)]
#[test]
fn persist_checked_does_not_normalize_a_verbatim_basename() {
    let dir = tempfile::tempdir().unwrap();
    let path = fs::canonicalize(dir.path()).unwrap().join("New.txt.");
    let error = persist_checked(
        &path,
        ParentPolicy::RequireExisting,
        |_| Ok(()),
        |w| w.write_all(b"new"),
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn visited_save_works_with_write_and_search_but_no_directory_read() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("note.txt");
    fs::write(&target, b"old").unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o300)).unwrap();
    let result = persist_checked(
        &target,
        ParentPolicy::RequireExisting,
        |_| Ok(()),
        |w| w.write_all(b"new"),
    );
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    result.unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"new");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn missing_parent_directory_returns_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("no_such_dir").join("file.txt");
    let err = persist_checked(
        &path,
        ParentPolicy::RequireExisting,
        |_| Ok(()),
        |w| w.write_all(b"abc"),
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
}

#[test]
fn failed_rename_preserves_target_and_cleans_tmp() {
    let dir = tempfile::tempdir().unwrap();
    let target_dir = dir.path().join("is_a_dir");
    fs::create_dir(&target_dir).unwrap();

    let err = persist_checked(
        &target_dir,
        ParentPolicy::RequireExisting,
        |_| Ok(()),
        |w| w.write_all(b"should not survive"),
    )
    .unwrap_err();
    assert_ne!(err.kind(), io::ErrorKind::NotFound);
    let leftover_tmps: Vec<DirEntry> = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftover_tmps.is_empty());
    assert!(target_dir.is_dir());
}

#[test]
fn writer_error_aborts_without_checking_or_replacing_the_target() {
    let dir = tempfile::tempdir().unwrap();
    let parent = Dir::open_ambient_dir(dir.path(), ambient_authority()).unwrap();
    let name = OsStr::new("note.txt");
    let target = dir.path().join(name);
    fs::write(&target, b"old").unwrap();

    let error = persist(
        &parent,
        name,
        None,
        Some(&|| panic!("commit must not be checked after a writer error")),
        |w| {
            w.write_all(b"partial")?;
            Err(io::Error::other("writer failed"))
        },
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "writer failed");
    assert_eq!(fs::read(&target).unwrap(), b"old");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn persist_preserves_write_order() {
    let dir = tempfile::tempdir().unwrap();
    let parent = Dir::open_ambient_dir(dir.path(), ambient_authority()).unwrap();
    let name = OsStr::new("rec.bin");

    persist(&parent, name, None, None, |w| {
        w.write_all(b"HDR\x01")?;
        w.write_all(b"line1\r\nline2")
    })
    .unwrap();
    assert_eq!(
        fs::read(dir.path().join(name)).unwrap(),
        b"HDR\x01line1\r\nline2"
    );
}

#[test]
fn create_and_rollback_removes_only_newly_created_directories_on_failure() {
    let dir = tempfile::tempdir().unwrap();
    let existing = dir.path().join("existing");
    fs::create_dir(&existing).unwrap();
    let sentinel = existing.join("keep.txt");
    fs::write(&sentinel, b"keep").unwrap();

    let target = existing.join("a/b/new.txt");
    let err = persist_checked(
        &target,
        ParentPolicy::CreateAndRollback,
        |_| Err(io::Error::other("injected validation failure")),
        |w| w.write_all(b"data"),
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Other);

    assert!(!existing.join("a").exists());
    assert_eq!(fs::read(&sentinel).unwrap(), b"keep");
}

#[test]
fn create_and_rollback_preserves_committed_file_on_post_rename_failure() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("a/b/new.txt");
    let calls = std::cell::Cell::new(0);

    let err = persist_checked(
        &target,
        ParentPolicy::CreateAndRollback,
        |_| {
            let n = calls.replace(calls.get() + 1);
            if n == 2 {
                Err(io::Error::other("post-rename validation failure"))
            } else {
                Ok(())
            }
        },
        |w| w.write_all(b"data"),
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Other);
    assert_eq!(fs::read(&target).unwrap(), b"data");
}

#[test]
fn create_and_rollback_preserves_non_empty_created_parent_on_failure() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("a/b/new.txt");
    let concurrent = dir.path().join("a/other.txt");

    let err = persist_checked(
        &target,
        ParentPolicy::CreateAndRollback,
        |_| {
            fs::write(&concurrent, b"keep").unwrap();
            Err(io::Error::other("injected validation failure"))
        },
        |w| w.write_all(b"data"),
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Other);

    assert!(!dir.path().join("a/b").exists());
    assert_eq!(fs::read(&concurrent).unwrap(), b"keep");
}

#[test]
fn create_and_rollback_cleans_created_directories_across_cur_dir_segment() {
    let dir = tempfile::tempdir().unwrap();
    let existing = dir.path().join("existing");
    fs::create_dir(&existing).unwrap();

    let target = existing.join("a").join(".").join("b").join("new.txt");
    let err = persist_checked(
        &target,
        ParentPolicy::CreateAndRollback,
        |_| Err(io::Error::other("injected validation failure")),
        |w| w.write_all(b"data"),
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Other);

    assert!(!existing.join("a").exists());
}

#[test]
fn read_bounded_handles_missing_oversized_and_loaded_files() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.txt");
    assert!(matches!(
        read_bounded(&missing, 10, |_| Ok(Vec::<u8>::new())).unwrap(),
        BoundedRead::Missing
    ));

    let big = dir.path().join("big.txt");
    fs::write(&big, b"0123456789").unwrap();
    assert!(matches!(
        read_bounded::<()>(&big, 4, |_| unreachable!()).unwrap(),
        BoundedRead::TooLarge {
            len: 10,
            max_size: 4
        }
    ));

    let loaded = read_bounded(&big, 10, |limited| {
        read_chunks(
            limited,
            Vec::new(),
            |mut acc, chunk| -> Result<Vec<u8>, ()> {
                acc.extend_from_slice(chunk);
                Ok(acc)
            },
            |()| io::Error::other("unreachable"),
        )
    })
    .unwrap();
    match loaded {
        BoundedRead::Loaded { value, metadata } => {
            assert_eq!(value, b"0123456789");
            assert_eq!(metadata.len(), 10);
        }
        _ => panic!("expected loaded file"),
    }
}
