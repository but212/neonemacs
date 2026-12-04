#[cfg(windows)]
use super::Dir;
use super::persist_with;
#[cfg(unix)]
use super::{check_visited_parent, dir_id, open_ambient_dir, persist};
#[cfg(unix)]
use std::ffi::OsStr;
#[cfg(windows)]
use std::fs::DirEntry;
use std::{fs, io};

#[cfg(windows)]
#[test]
fn staged_file_cannot_be_replaced_before_commit_or_failure_cleanup() {
    for cancel in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("note.txt");
        fs::write(&target, b"old").unwrap();
        let checks = std::cell::Cell::new(0);
        let check = |_: &cap_std::fs::Dir| {
            if checks.replace(checks.get() + 1) == 0 {
                let staging = fs::read_dir(dir.path())?
                    .map(|entry| entry.unwrap().path())
                    .find(|path| path != &target)
                    .expect("the staged file exists before rename");
                let moved = dir.path().join("moved");
                if fs::rename(&staging, &moved).is_ok() {
                    fs::write(staging, b"replacement")?;
                }
                assert!(
                    !moved.exists(),
                    "the live staging handle must prevent replacement"
                );
                if cancel {
                    return Err(io::Error::other("canceled before commit"));
                }
            }
            Ok(())
        };
        let result = persist_with(
            &target,
            |_| Ok((None, None, check)),
            |w| w.write_all(b"new"),
        );
        if cancel {
            assert_eq!(result.unwrap_err().to_string(), "canceled before commit");
            assert_eq!(fs::read(&target).unwrap(), b"old");
        } else {
            result.unwrap();
            assert_eq!(fs::read(&target).unwrap(), b"new");
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[test]
fn failed_post_rename_check_does_not_remove_a_reused_temp_path() {
    use std::path::{Path, PathBuf};

    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("note.txt");
    fs::write(&target, b"old").unwrap();
    let staging = std::cell::OnceCell::<PathBuf>::new();
    let check = |_: &cap_std::fs::Dir| {
        if let Some(path) = staging.get() {
            assert_eq!(fs::read(&target).unwrap(), b"new");
            assert!(!Path::exists(path));
            fs::write(path, b"keep")?;
            Err(io::Error::other("save destination changed"))
        } else {
            assert_eq!(fs::read(&target).unwrap(), b"old");
            let path = fs::read_dir(dir.path())?
                .map(|entry| entry.unwrap().path())
                .find(|path| path != &target)
                .expect("the staged file exists before rename");
            staging.set(path).unwrap();
            Ok(())
        }
    };
    let result = persist_with(
        &target,
        |_| Ok((None, None, check)),
        |w| w.write_all(b"new"),
    );
    assert_eq!(result.unwrap_err().to_string(), "save destination changed");
    assert_eq!(fs::read(staging.into_inner().unwrap()).unwrap(), b"keep");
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
    let expected = dir_id(&parent).unwrap();
    let result = persist(
        &parent,
        OsStr::new("note.txt"),
        None,
        Some(&|| check_visited_parent(&original, expected)),
        |w| w.write_all(b"new"),
    );
    assert_eq!(result.unwrap_err().to_string(), "save directory changed");
    assert_eq!(fs::read(&path).unwrap(), b"other");
    assert_eq!(fs::read(moved.join("note.txt")).unwrap(), b"old");
    assert_eq!(fs::read_dir(&moved).unwrap().count(), 1);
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

    let err = persist_with(
        &target,
        |_| Ok((Some(perms), None, |_: &Dir| Ok(()))),
        |w| w.write_all(b"overwrite"),
    )
    .unwrap_err();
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

    // Clear `FILE_ATTRIBUTE_READONLY` so `TempDir` can clean up the fixture.
    #[allow(clippy::permissions_set_readonly_false)]
    {
        let mut cleanup = fs::metadata(&target).unwrap().permissions();
        cleanup.set_readonly(false);
        fs::set_permissions(&target, cleanup).unwrap();
    }
}
