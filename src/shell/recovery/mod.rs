//! Crash-safe idle auto-backup persistence (`I-61` ~ `I-66`).

mod cleanup;
mod dir;
mod format;
mod probe;
mod worker;

pub(super) use cleanup::remove_recovery_snapshots;
pub use dir::recovery_dir;
pub use format::{RecoveryMeta, RecoverySnapshot, parse_recovery_file, recovery_file_name};
pub(super) use probe::probe_directory;
pub use worker::{RecoveryWorker, write_recovery_file};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::effect::RecoveredFile;
    use crate::core::{BufferId, Doc, Eol};
    #[cfg(unix)]
    use cleanup::CleanupPlan;
    use dir::{RecoveryDir, private_tempdir};
    use probe::find_latest_recovery_in;
    use std::fs;
    use std::path::Path;

    fn find_latest_recovery_with(
        dir: &Path,
        path: &str,
        self_pid: u32,
        max_body_bytes: u64,
        is_alive: impl Fn(u32) -> bool,
    ) -> std::io::Result<Option<RecoveredFile>> {
        let directory = RecoveryDir::open(dir.to_path_buf(), false)?;
        find_latest_recovery_in(&directory, path, self_pid, max_body_bytes, is_alive)
    }

    #[cfg(unix)]
    #[test]
    fn default_worker_migrates_legacy_directory_without_losing_orphan_backup() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("recovery");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let orphan = write_recovery_file(
            &dir,
            100,
            &RecoverySnapshot {
                buffer_id: BufferId(1),
                path: Some("/work/note.txt".to_owned()),
                name: "note.txt".to_owned(),
                doc: Doc::from_bytes(b"unsaved"),
                eol: Eol::Lf,
            },
        )
        .unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let link = base.path().join("link");
        symlink(&dir, &link).unwrap();
        assert!(RecoveryWorker::spawn_in(link.join("."), 500, true).is_err());
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o755
        );

        fs::set_permissions(&dir, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(RecoveryWorker::spawn_in(dir.clone(), 500, true).is_err());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();

        // A startup probe may run before the backup worker exists.
        assert!(probe_directory(&dir, "/work/note.txt", 100, false).is_err());
        assert!(probe_directory(&dir, "/work/note.txt", 100, true).is_ok());
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let worker = RecoveryWorker::spawn_in(dir.clone(), 500, true).unwrap();
        worker.drain_and_stop();
        let RecoveredFile { cleanup, doc, .. } =
            find_latest_recovery_with(&dir, "/work/note.txt", 500, 100, |_| false)
                .unwrap()
                .unwrap();
        let plan = CleanupPlan::from_token(&cleanup).unwrap();
        assert_eq!(plan.snapshots.len(), 1);
        assert_eq!(plan.snapshots[0].name, orphan.file_name().unwrap());
        assert_eq!(doc, Doc::from_bytes(b"unsaved"));
    }

    #[cfg(unix)]
    #[test]
    fn worker_rejects_shared_and_symlinked_recovery_directories_without_chmod() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let base = tempfile::tempdir().unwrap();
        let shared = base.path().join("shared");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o750)).unwrap();
        let link = base.path().join("recovery");
        symlink(&shared, &link).unwrap();

        assert!(RecoveryWorker::spawn_in(shared.clone(), 1234, false).is_err());
        assert!(RecoveryWorker::spawn_in(link.clone(), 1234, false).is_err());
        assert!(probe_directory(&shared, "/work/note.txt", 1234, false).is_err());
        assert!(probe_directory(&link.join("."), "/work/note.txt", 1234, true).is_err());
        assert_eq!(
            fs::metadata(&shared).unwrap().permissions().mode() & 0o777,
            0o750
        );

        fs::set_permissions(&shared, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(RecoveryWorker::spawn_in(link.join("."), 1234, false).is_err());
        assert!(RecoveryWorker::spawn_in(link, 1234, false).is_err());
        RecoveryWorker::spawn_in(shared, 1234, false)
            .unwrap()
            .drain_and_stop();
    }

    #[cfg(unix)]
    #[test]
    fn directory_replacement_does_not_redirect_the_worker_or_probe() {
        use std::os::unix::fs::symlink;
        use std::thread;
        use std::time::{Duration, Instant};

        let base = private_tempdir();
        let path = base.path().join("recovery");
        let moved = base.path().join("moved");
        let other = private_tempdir();
        let worker = RecoveryWorker::spawn_in(path.clone(), 9003, false).unwrap();
        let target = "/work/note.txt";
        let mut snap = RecoverySnapshot {
            buffer_id: BufferId(1),
            path: Some(target.to_owned()),
            name: "note.txt".to_owned(),
            doc: Doc::from_bytes(b"original"),
            eol: Eol::Lf,
        };
        let original = write_recovery_file(&path, 9003, &snap).unwrap();
        let orphan = write_recovery_file(&path, 9004, &snap).unwrap();
        snap.doc = Doc::from_bytes(b"other directory");
        let unrelated = write_recovery_file(other.path(), 9004, &snap).unwrap();
        let unrelated_bytes = fs::read(&unrelated).unwrap();

        let RecoveredFile { cleanup, doc, .. } =
            find_latest_recovery_in(worker.recovery_dir(), target, 9003, 100, |_| false)
                .unwrap()
                .unwrap();
        assert_eq!(doc, Doc::from_bytes(b"original"));

        fs::rename(&path, &moved).unwrap();
        symlink(other.path(), &path).unwrap();
        assert!(probe_directory(&path, target, 9003, false).is_err());
        assert!(remove_recovery_snapshots(&cleanup).is_err());
        // Another real, private directory at the path is also a replacement.
        fs::remove_file(&path).unwrap();
        fs::rename(other.path(), &path).unwrap();
        let error = remove_recovery_snapshots(&cleanup).unwrap_err();
        assert!(error.to_string().contains("recovery directory changed"));

        worker.enqueue_remove(snap.buffer_id, snap.path.clone());
        snap.buffer_id = BufferId(2);
        let new_name = recovery_file_name(9003, snap.buffer_id, Some(target));
        worker.enqueue_write(snap);
        let old_file = moved.join(original.file_name().unwrap());
        let deadline = Instant::now() + Duration::from_secs(2);
        let error = loop {
            if let Some(failure) = worker.take_write_failures().next() {
                assert_eq!(failure.snapshot.buffer_id, BufferId(2));
                break failure.error;
            }
            assert!(
                Instant::now() < deadline,
                "worker did not report a detached directory"
            );
            thread::sleep(Duration::from_millis(10));
        };
        assert!(error.to_string().contains("recovery directory changed"));
        worker.drain_and_stop();
        assert!(!old_file.exists());
        assert!(!moved.join(&new_name).exists());
        assert!(moved.join(orphan.file_name().unwrap()).exists());
        assert_eq!(
            fs::read(path.join(unrelated.file_name().unwrap())).unwrap(),
            unrelated_bytes
        );
        assert!(!path.join(new_name).exists());
    }

    #[test]
    fn cleanup_skips_replaced_snapshot_and_removes_unchanged_snapshot() {
        let dir = private_tempdir();
        let target = "/work/note.txt";
        let mut snap = RecoverySnapshot {
            buffer_id: BufferId(1),
            path: Some(target.to_owned()),
            name: "note.txt".to_owned(),
            doc: Doc::from_bytes(b"original"),
            eol: Eol::Lf,
        };
        let replaced = write_recovery_file(dir.path(), 101, &snap).unwrap();
        let unchanged = write_recovery_file(dir.path(), 102, &snap).unwrap();
        let cleanup = find_latest_recovery_with(dir.path(), target, 500, 100, |_| false)
            .unwrap()
            .unwrap()
            .cleanup;
        snap.doc = Doc::from_bytes(b"replacement");
        write_recovery_file(dir.path(), 101, &snap).unwrap();
        let replacement_bytes = fs::read(&replaced).unwrap();

        let error = remove_recovery_snapshots(&cleanup).unwrap_err();
        assert!(error.to_string().contains("changed since the probe"));
        assert_eq!(fs::read(replaced).unwrap(), replacement_bytes);
        assert!(!unchanged.exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
