//! Background coalescing backup worker and atomic `.rec` persistence (`I-64`, `I-65`, `I-66`).

use super::dir::RecoveryDir;
use super::format::{
    MAX_RECOVERY_BODY_BYTES, RecoverySnapshot, check_body_size, encode_header, encoded_body_len,
    recovery_file_name,
};
use crate::core::{BufferId, encode_doc_eol};
use cap_std::fs::Dir;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
enum BufferBackupOp {
    Write(RecoverySnapshot),
    Remove,
}

pub(in crate::shell) struct BackupFailure {
    pub(in crate::shell) snapshot: RecoverySnapshot,
    pub(in crate::shell) error: io::Error,
}

type BackupKey = (BufferId, Option<String>);

#[derive(Default)]
struct QueueState {
    pending: BTreeMap<BackupKey, BufferBackupOp>,
    failed_writes: BTreeMap<BackupKey, BackupFailure>,
    shutdown: bool,
}

/// Single background worker that coalesces per-buffer backup operations (`I-64`, `I-66`).
pub struct RecoveryWorker {
    dir: RecoveryDir,
    pid: u32,
    shared: Arc<(Mutex<QueueState>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl RecoveryWorker {
    pub(in crate::shell) fn spawn_in(
        dir: PathBuf,
        pid: u32,
        migrate_legacy: bool,
    ) -> io::Result<Self> {
        let dir = RecoveryDir::create_and_open(dir, migrate_legacy)?;
        let worker_dir = dir.try_clone()?;
        let shared = Arc::new((Mutex::new(QueueState::default()), Condvar::new()));
        let worker_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("neonemacs-recovery".to_owned())
            .spawn(move || worker_loop(&worker_dir, pid, &worker_shared))?;
        Ok(Self {
            dir,
            pid,
            shared,
            handle: Some(handle),
        })
    }

    #[cfg(all(test, unix))]
    pub(super) fn recovery_dir(&self) -> &RecoveryDir {
        &self.dir
    }

    /// Enqueues a non-blocking snapshot write, replacing any older pending op for `(buffer_id, path)`.
    pub fn enqueue_write(&self, snapshot: RecoverySnapshot) {
        let key = (snapshot.buffer_id, snapshot.path.clone());
        self.enqueue(key, BufferBackupOp::Write(snapshot));
    }

    /// Enqueues a non-blocking removal of the recovery artifact for `(buffer_id, path)` (`I-65`).
    pub fn enqueue_remove(&self, buffer_id: BufferId, path: Option<String>) {
        self.enqueue((buffer_id, path), BufferBackupOp::Remove);
    }

    fn enqueue(&self, key: BackupKey, op: BufferBackupOp) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut state) = lock.lock()
            && !state.shutdown
        {
            state.pending.insert(key, op);
            cvar.notify_one();
        }
    }

    /// Takes the latest failed write per backup key, without waiting for disk I/O.
    pub(in crate::shell) fn take_write_failures(&self) -> impl Iterator<Item = BackupFailure> {
        self.shared
            .0
            .lock()
            .map(|mut state| std::mem::take(&mut state.failed_writes))
            .unwrap_or_default()
            .into_values()
    }

    /// Drains pending operations, stops the worker, and removes all recovery files for `self.pid` (`I-65`).
    pub fn drain_and_stop(mut self) {
        self.stop_and_join();
        cleanup_pid_files_in(self.dir.dir(), self.pid);
    }

    fn stop_and_join(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        let (lock, cvar) = &*self.shared;
        if let Ok(mut state) = lock.lock() {
            state.shutdown = true;
            cvar.notify_one();
        }
        let _ = handle.join();
    }
}

impl Drop for RecoveryWorker {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

fn worker_loop(dir: &RecoveryDir, pid: u32, shared: &(Mutex<QueueState>, Condvar)) {
    let (lock, cvar) = shared;
    loop {
        let ((buffer_id, path), op) = {
            let Ok(mut state) = lock.lock() else {
                return;
            };
            loop {
                if let Some(op) = state.pending.pop_first() {
                    break op;
                }
                if state.shutdown {
                    return;
                }
                state = match cvar.wait(state) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
        };

        match op {
            BufferBackupOp::Write(snap) => {
                let result = dir
                    .reopen_verified()
                    .and_then(|_| write_recovery_snapshot(dir.dir(), pid, &snap))
                    .and_then(|_| dir.reopen_verified());
                if let Ok(mut state) = lock.lock() {
                    let key = (buffer_id, path);
                    match result {
                        Ok(_) => {
                            state.failed_writes.remove(&key);
                        }
                        Err(error) => {
                            state.failed_writes.insert(
                                key,
                                BackupFailure {
                                    snapshot: snap,
                                    error,
                                },
                            );
                        }
                    }
                }
            }
            BufferBackupOp::Remove => {
                let _ = dir
                    .dir()
                    .remove_file(recovery_file_name(pid, buffer_id, path.as_deref()));
                if let Ok(mut state) = lock.lock() {
                    state.failed_writes.remove(&(buffer_id, path));
                }
            }
        }
    }
}

/// Writes one recovery snapshot atomically to `dir` via `registore` (`I-62`, `I-66`).
///
/// # Errors
/// Returns `io::Error` if the snapshot exceeds recovery limits or cannot be persisted.
#[doc(hidden)]
pub fn write_recovery_file(dir: &Path, pid: u32, snap: &RecoverySnapshot) -> io::Result<PathBuf> {
    let directory = RecoveryDir::open(dir.to_path_buf(), false)?;
    write_recovery_snapshot(directory.dir(), pid, snap).map(|name| dir.join(name))
}

fn write_recovery_snapshot(dir: &Dir, pid: u32, snap: &RecoverySnapshot) -> io::Result<String> {
    check_body_size(encoded_body_len(snap), MAX_RECOVERY_BODY_BYTES)?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let header = encode_header(pid, snap, ts)?;
    let name = recovery_file_name(pid, snap.buffer_id, snap.path.as_deref());
    #[cfg(unix)]
    let perms = {
        use std::os::unix::fs::PermissionsExt;
        Some(fs::Permissions::from_mode(0o600))
    };
    #[cfg(not(unix))]
    let perms = None;
    persist_snapshot(dir, name.as_ref(), &header, snap, perms)?;
    Ok(name)
}

pub(super) fn persist_snapshot(
    dir: &Dir,
    name: &OsStr,
    header: &[u8],
    snap: &RecoverySnapshot,
    permissions: Option<fs::Permissions>,
) -> io::Result<()> {
    registore::persist(dir, name, permissions, None, |w| {
        w.write_all(header)?;
        encode_doc_eol(&snap.doc, snap.eol, |chunk| w.write_all(chunk))
    })
}

/// Removes `.rec` files belonging to `pid` from a validated recovery directory (`I-65`).
fn cleanup_pid_files_in(dir: &Dir, pid: u32) {
    let prefix = format!("{pid}-");
    let Ok(entries) = dir.entries() else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let lossy = name.to_string_lossy();
        if lossy.starts_with(&prefix) && lossy.ends_with(".rec") {
            let _ = dir.remove_file(name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Doc, Eol};
    use crate::shell::recovery::dir::private_tempdir;
    use crate::shell::recovery::format::{MAX_RECOVERY_HEADER_BYTES, parse_recovery_file};

    #[test]
    fn recovery_file_roundtrip_preserves_metadata_and_body() {
        let dir = private_tempdir();
        let snap = RecoverySnapshot {
            buffer_id: BufferId(7),
            path: Some("/tmp/dir\nname\\file.txt".to_owned()),
            name: "file.txt".to_owned(),
            doc: Doc::from_bytes(b"hello\nworld"),
            eol: Eol::Crlf,
        };

        let file = write_recovery_file(dir.path(), 4242, &snap).unwrap();
        let raw = fs::read(&file).unwrap();
        let (meta, body) = parse_recovery_file(&raw).unwrap();

        assert_eq!(meta.pid, 4242);
        assert_eq!(meta.buffer_id, BufferId(7));
        assert_eq!(meta.eol, Eol::Crlf);
        assert_eq!(meta.name, "file.txt");
        assert_eq!(meta.path.as_deref(), Some("/tmp/dir\nname\\file.txt"));
        assert_eq!(body, b"hello\r\nworld");
    }

    #[test]
    fn worker_coalesces_writes_and_cleans_on_drain() {
        let dir = private_tempdir();
        let worker = RecoveryWorker::spawn_in(dir.path().to_path_buf(), 9001, false).unwrap();

        worker.enqueue_write(RecoverySnapshot {
            buffer_id: BufferId(1),
            path: None,
            name: "*scratch*".to_owned(),
            doc: Doc::from_bytes(b"first"),
            eol: Eol::Lf,
        });
        worker.enqueue_write(RecoverySnapshot {
            buffer_id: BufferId(1),
            path: None,
            name: "*scratch*".to_owned(),
            doc: Doc::from_bytes(b"latest"),
            eol: Eol::Lf,
        });

        let expected = dir.path().join(recovery_file_name(9001, BufferId(1), None));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if let Ok(bytes) = fs::read(&expected)
                && let Ok((_, body)) = parse_recovery_file(&bytes)
                && body == b"latest"
            {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }

        let raw = fs::read(&expected).unwrap();
        let (_, body) = parse_recovery_file(&raw).unwrap();
        assert_eq!(body, b"latest");

        worker.drain_and_stop();
        assert!(!expected.exists());
    }

    #[test]
    fn worker_keeps_remove_for_old_path_when_write_for_new_path_is_pending() {
        let dir = private_tempdir();
        let worker = RecoveryWorker::spawn_in(dir.path().to_path_buf(), 9002, false).unwrap();

        let old_file = write_recovery_file(
            dir.path(),
            9002,
            &RecoverySnapshot {
                buffer_id: BufferId(1),
                path: Some("a.txt".to_owned()),
                name: "a.txt".to_owned(),
                doc: Doc::from_bytes(b"old"),
                eol: Eol::Lf,
            },
        )
        .unwrap();
        assert!(old_file.exists());

        // Hold the queue lock while enqueuing both ops so they coalesce in `pending` before the worker pops.
        {
            let (lock, cvar) = &*worker.shared;
            let mut state = lock.lock().unwrap();
            state.pending.insert(
                (BufferId(1), Some("a.txt".to_owned())),
                BufferBackupOp::Remove,
            );
            state.pending.insert(
                (BufferId(1), Some("b.txt".to_owned())),
                BufferBackupOp::Write(RecoverySnapshot {
                    buffer_id: BufferId(1),
                    path: Some("b.txt".to_owned()),
                    name: "b.txt".to_owned(),
                    doc: Doc::from_bytes(b"new"),
                    eol: Eol::Lf,
                }),
            );
            drop(state);
            cvar.notify_one();
        }

        let new_file = dir
            .path()
            .join(recovery_file_name(9002, BufferId(1), Some("b.txt")));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if !old_file.exists() && new_file.exists() {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }

        assert!(!old_file.exists(), "old .rec file should be removed");
        assert!(new_file.exists(), "new .rec file should be written");
        worker.drain_and_stop();
    }

    #[test]
    fn cleanup_pid_files_removes_only_matching_pid_rec_files() {
        let dir = private_tempdir();
        let snap = RecoverySnapshot {
            buffer_id: BufferId(9),
            path: Some("dir/file.txt".to_owned()),
            name: "my-buf".to_owned(),
            doc: Doc::from_bytes(b"body"),
            eol: Eol::Lf,
        };
        let rec_path = write_recovery_file(dir.path(), 777, &snap).unwrap();

        // Cleanup removes only `<pid>-*.rec` and preserves other extensions or PIDs.
        let keep_non_rec = dir.path().join("777-1-00.txt");
        let keep_other_pid = dir.path().join("778-1-00.rec");
        fs::write(&keep_non_rec, b"keep").unwrap();
        fs::write(&keep_other_pid, b"keep").unwrap();
        let directory = RecoveryDir::open(dir.path().to_path_buf(), false).unwrap();
        cleanup_pid_files_in(directory.dir(), 777);
        assert!(!rec_path.exists());
        assert!(keep_non_rec.exists());
        assert!(keep_other_pid.exists());
    }

    #[test]
    fn worker_drain_cleans_existing_snapshot() {
        let dir = private_tempdir();
        let rec_file = write_recovery_file(
            dir.path(),
            4321,
            &RecoverySnapshot {
                buffer_id: BufferId(1),
                path: None,
                name: "*scratch*".to_owned(),
                doc: Doc::from_bytes(b"x"),
                eol: Eol::Lf,
            },
        )
        .unwrap();
        assert!(rec_file.exists());

        let worker = RecoveryWorker::spawn_in(dir.path().to_path_buf(), 4321, false).unwrap();
        worker.drain_and_stop();
        assert!(!rec_file.exists());
    }

    #[test]
    fn write_rejects_oversized_header_without_creating_a_snapshot() {
        let dir = private_tempdir();
        let snap = RecoverySnapshot {
            buffer_id: BufferId(1),
            path: None,
            name: "a".repeat(MAX_RECOVERY_HEADER_BYTES),
            doc: Doc::default(),
            eol: Eol::Lf,
        };
        let error = write_recovery_file(dir.path(), 1, &snap).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "recovery header exceeds size limit");
        assert!(fs::read_dir(dir.path()).unwrap().next().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn unix_recovery_dir_and_rec_files_have_restricted_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let base = tempfile::tempdir().unwrap();
        let rec_dir = base.path().join("recovery");
        let worker = RecoveryWorker::spawn_in(rec_dir.clone(), 1234, false).unwrap();
        let dir_mode = fs::metadata(&rec_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);

        let rec_file = write_recovery_file(
            &rec_dir,
            1234,
            &RecoverySnapshot {
                buffer_id: BufferId(1),
                path: Some("/secret/.env".to_owned()),
                name: ".env".to_owned(),
                doc: Doc::from_bytes(b"SECRET=1"),
                eol: Eol::Lf,
            },
        )
        .unwrap();
        let file_mode = fs::metadata(&rec_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);
        worker.drain_and_stop();
    }

    #[cfg(windows)]
    #[test]
    fn worker_keeps_windows_recovery_directory_open_without_delete_sharing() {
        let base = private_tempdir();
        let path = base.path().join("recovery");
        let moved = base.path().join("moved");
        let worker = RecoveryWorker::spawn_in(path.clone(), 9003, false).unwrap();
        assert!(fs::rename(&path, &moved).is_err());
        worker.drain_and_stop();
        fs::rename(path, moved).unwrap();
    }
}
