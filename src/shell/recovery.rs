//! Crash-safe idle auto-backup persistence (`I-61` ~ `I-66`).

mod format;

use crate::core::effect::{RecoveredFile, RecoveryCleanup};
use crate::core::{BufferId, Doc, DocBuilder, Eol, EolStreamDecoder, FilePath, encode_doc_eol};
use crate::shell::{file, xdg_env_path};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, DirBuilder, File, OpenOptions};
use format::{
    MAX_RECOVERY_BODY_BYTES, REC_HEADER_PREFIX_LEN, check_body_size, encode_header,
    encoded_body_len, parse_header_prefix, parse_recovery_header,
};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

pub use format::{RecoveryMeta, RecoverySnapshot, recovery_file_name};

#[derive(Debug, Clone)]
enum BufferBackupOp {
    Write(RecoverySnapshot),
    Remove,
}

pub(super) struct BackupFailure {
    pub(super) snapshot: RecoverySnapshot,
    pub(super) error: io::Error,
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
    directory: Dir,
    pid: u32,
    shared: Arc<(Mutex<QueueState>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

fn open_recovery_directory(dir: &Path, migrate_legacy: bool) -> io::Result<Dir> {
    // Strip trailing separators and `.` so the check applies to the directory entry itself.
    let entry: PathBuf = dir.components().collect();
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use rustix::process::geteuid;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

        let directory = fs::OpenOptions::new()
            .read(true)
            .custom_flags((OFlags::DIRECTORY | OFlags::NOFOLLOW).bits() as i32)
            .open(entry)?;
        let meta = directory.metadata()?;
        let mode = meta.permissions().mode();
        let private = mode & 0o077 == 0;
        if meta.uid() != geteuid().as_raw() || !(private || migrate_legacy && mode & 0o022 == 0) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "recovery path must be a private, user-owned directory",
            ));
        }
        if !private {
            directory.set_permissions(fs::Permissions::from_mode(0o700))?;
        }
        Ok(Dir::from_std_file(directory))
    }
    #[cfg(not(unix))]
    {
        use cap_std::ambient_authority;

        let _ = migrate_legacy;
        if let (Some(parent), Some(name)) = (registore::non_empty_parent(&entry), entry.file_name())
        {
            Dir::open_ambient_dir(parent, ambient_authority())?.open_dir_nofollow(name)
        } else {
            Dir::open_ambient_dir(entry, ambient_authority())
        }
    }
}

impl RecoveryWorker {
    pub(super) fn spawn_in(dir: PathBuf, pid: u32, migrate_legacy: bool) -> io::Result<Self> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir)?;
        let directory = open_recovery_directory(&dir, migrate_legacy)?;
        let worker_dir = directory.try_clone()?;
        let directory_id = registore::FileId::of_dir(&directory)?;
        let shared = Arc::new((Mutex::new(QueueState::default()), Condvar::new()));
        let worker_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("neonemacs-recovery".to_owned())
            .spawn(move || worker_loop(&dir, &worker_dir, directory_id, pid, &worker_shared))?;
        Ok(Self {
            directory,
            pid,
            shared,
            handle: Some(handle),
        })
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
    pub(super) fn take_write_failures(&self) -> impl Iterator<Item = BackupFailure> {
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
        cleanup_pid_files_in(&self.directory, self.pid);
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

fn worker_loop(
    dir_path: &Path,
    dir: &Dir,
    directory_id: registore::FileId,
    pid: u32,
    shared: &(Mutex<QueueState>, Condvar),
) {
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
                let result = reopen_same_directory(dir_path, directory_id)
                    .and_then(|_| write_recovery_snapshot(dir, pid, &snap))
                    .and_then(|_| reopen_same_directory(dir_path, directory_id));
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
                let _ = dir.remove_file(recovery_file_name(pid, buffer_id, path.as_deref()));
                if let Ok(mut state) = lock.lock() {
                    state.failed_writes.remove(&(buffer_id, path));
                }
            }
        }
    }
}

/// Resolves `$XDG_STATE_HOME/neonemacs/recovery` (or `~/.local/state/neonemacs/recovery`).
#[must_use]
pub fn recovery_dir() -> Option<PathBuf> {
    xdg_env_path("XDG_STATE_HOME", &[".local", "state"], "recovery")
}

fn read_recovery_header(reader: &mut impl Read) -> io::Result<(RecoveryMeta, u64)> {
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

/// Writes one recovery snapshot atomically to `dir` via `registore` (`I-62`, `I-66`).
///
/// # Errors
/// Returns `io::Error` if the snapshot exceeds recovery limits or cannot be persisted.
#[doc(hidden)]
pub fn write_recovery_file(dir: &Path, pid: u32, snap: &RecoverySnapshot) -> io::Result<PathBuf> {
    let directory = open_recovery_directory(dir, false)?;
    write_recovery_snapshot(&directory, pid, snap).map(|name| dir.join(name))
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

fn persist_snapshot(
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

/// Returns whether `pid` currently refers to a live OS process.
#[must_use]
fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let Some(pid) = i32::try_from(pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
        else {
            return false;
        };
        matches!(
            rustix::process::test_kill_process(pid),
            Ok(()) | Err(rustix::io::Errno::PERM)
        )
    }
    #[cfg(windows)]
    {
        let Ok(out) = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
        else {
            return false;
        };
        if !out.status.success() {
            return false;
        }
        let needle = format!(",\"{pid}\",");
        String::from_utf8_lossy(&out.stdout).contains(&needle)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

fn decode_recovery_body(file: &mut impl Read, eol: Eol, body_len: u64) -> io::Result<Doc> {
    let mut limited = file.take(body_len);
    let doc = match eol {
        Eol::Lf => file::read_doc_chunks(&mut limited, DocBuilder::new(), |b, chunk| {
            b.try_push_bytes(chunk)
        })?
        .try_finish(),
        Eol::Crlf => file::read_doc_chunks(&mut limited, EolStreamDecoder::new(), |d, chunk| {
            d.try_push_chunk(chunk)
        })?
        .try_finish()
        .map(|(doc, _)| doc),
    }
    .map_err(|_| io::ErrorKind::OutOfMemory)?;
    if limited.limit() != 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "recovery body ended before its measured length",
        ));
    }
    Ok(doc)
}

/// Finds and decodes the newest matching orphan `.rec` in `dir`, excluding `self_pid` and live
/// PIDs, and records the identities of matching snapshots for later cleanup.
///
/// # Errors
/// Reports unsafe directories, scan errors and an unreadable or oversized body in the newest
/// matching snapshot. A missing directory has no snapshots.
pub(super) fn probe_directory(
    dir: &Path,
    path: &str,
    self_pid: u32,
    migrate_legacy: bool,
) -> io::Result<Option<RecoveredFile>> {
    match open_recovery_directory(dir, migrate_legacy) {
        Ok(directory) => find_latest_recovery_in(
            &directory,
            dir,
            path,
            self_pid,
            MAX_RECOVERY_BODY_BYTES,
            is_pid_alive,
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn reopen_same_directory(path: &Path, expected: registore::FileId) -> io::Result<Dir> {
    let dir = open_recovery_directory(path, false)?;
    if registore::FileId::of_dir(&dir)? != expected {
        return Err(io::Error::other("recovery directory changed"));
    }
    Ok(dir)
}

struct CleanupPlan {
    directory: PathBuf,
    directory_id: registore::FileId,
    snapshots: Vec<RecoverySnapshotRef>,
}

struct RecoverySnapshotRef {
    name: OsString,
    file_id: registore::FileId,
}

impl CleanupPlan {
    fn from_token(token: &RecoveryCleanup) -> io::Result<Self> {
        let Some([directory, first, others @ ..]) = token.frames::<Self>() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a recovery probe token",
            ));
        };
        let (directory_id, directory) = decode_cleanup_entry(directory)?;
        let snapshots = core::iter::once(first)
            .chain(others)
            .map(|frame| {
                let (file_id, name) = decode_cleanup_entry(frame)?;
                Ok(RecoverySnapshotRef { name, file_id })
            })
            .collect::<io::Result<_>>()?;
        Ok(Self {
            directory: directory.into(),
            directory_id,
            snapshots,
        })
    }
}

// A frame holds a file identity (two little-endian u64s) and a native pathname.
// Only the shell uses this in-memory layout; it is not part of the .rec format.
fn encode_cleanup_entry(id: registore::FileId, name: &OsStr) -> Vec<u8> {
    let [dev, ino] = id.into();
    let mut frame = Vec::from(dev.to_le_bytes());
    frame.extend_from_slice(&ino.to_le_bytes());
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        frame.extend(name.encode_wide().flat_map(u16::to_le_bytes));
    }
    #[cfg(not(windows))]
    frame.extend_from_slice(name.as_encoded_bytes());
    frame
}

fn decode_cleanup_entry(frame: &[u8]) -> io::Result<(registore::FileId, OsString)> {
    let (dev, rest) = frame
        .split_first_chunk::<8>()
        .ok_or(io::ErrorKind::InvalidInput)?;
    let (ino, name) = rest
        .split_first_chunk::<8>()
        .ok_or(io::ErrorKind::InvalidInput)?;
    let id = [u64::from_le_bytes(*dev), u64::from_le_bytes(*ino)].into();
    #[cfg(windows)]
    let name = {
        use std::os::windows::ffi::OsStringExt;
        let (units, remainder) = name.as_chunks::<2>();
        if !remainder.is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let wide: Vec<u16> = units.iter().copied().map(u16::from_le_bytes).collect();
        if wide.contains(&0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        OsString::from_wide(&wide)
    };
    #[cfg(unix)]
    let name = {
        use std::os::unix::ffi::OsStrExt;
        if name.contains(&0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        OsStr::from_bytes(name).to_owned()
    };
    #[cfg(not(any(unix, windows)))]
    let name = OsString::from(std::str::from_utf8(name).map_err(|_| io::ErrorKind::InvalidInput)?);
    Ok((id, name))
}

/// Removes only snapshots whose directory and file identities still match the probe.
pub(super) fn remove_recovery_snapshots(cleanup: &RecoveryCleanup) -> io::Result<()> {
    let plan = CleanupPlan::from_token(cleanup)?;
    let dir = reopen_same_directory(&plan.directory, plan.directory_id)?;
    let (stage_name, stage) = create_cleanup_stage(&dir)?;
    let stage_path = plan.directory.join(stage_name);
    let mut first_error = None;
    for snapshot in &plan.snapshots {
        let result = remove_matching_snapshot(&dir, &stage, &stage_path, snapshot);
        if let Err(error) = result
            && error.kind() != io::ErrorKind::NotFound
        {
            first_error.get_or_insert(error);
        }
    }
    // Non-recursive: a mismatched entry kept in the stage must survive cleanup.
    let cleanup_result = stage.remove_open_dir();
    first_error.map_or(cleanup_result, Err)
}

fn remove_matching_snapshot(
    dir: &Dir,
    stage: &Dir,
    stage_path: &Path,
    snapshot: &RecoverySnapshotRef,
) -> io::Result<()> {
    let name = snapshot.name.as_os_str();
    let path = Path::new(name);
    if path.file_name() != Some(name) || path.extension() != Some(OsStr::new("rec")) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    verify_snapshot_id(dir, path, snapshot.file_id, || {
        format!("{} changed since the probe", path.display())
    })?;
    dir.rename(path, stage, path)?;

    // Only unlink the entry moved into our private directory. A replacement moved instead
    // of the snapshot is preserved here, without overwriting anything at its original name.
    delete_staged_snapshot(stage, path, snapshot.file_id)
        .map_err(|error| io::Error::other(format!("{}: {error}", stage_path.join(path).display())))
}

fn create_cleanup_stage(dir: &Dir) -> io::Result<(String, Dir)> {
    let builder = DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        use cap_std::fs::DirBuilderExt;
        let mut builder = builder;
        builder.mode(0o700);
        builder
    };
    registore::retry_unique_name(
        |pid, seq| format!(".cleanup-{pid}-{seq}"),
        |name| {
            dir.create_dir_with(name, &builder)?;
            dir.open_dir_nofollow(name)
        },
    )
    .map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            io::Error::other("cannot allocate recovery cleanup directory")
        } else {
            e
        }
    })
}

fn delete_staged_snapshot(stage: &Dir, path: &Path, expected: registore::FileId) -> io::Result<()> {
    verify_snapshot_id(stage, path, expected, || {
        "snapshot changed; staged entry preserved".to_owned()
    })?;
    stage.remove_file(path)
}

fn verify_snapshot_id(
    dir: &Dir,
    path: &Path,
    expected: registore::FileId,
    mismatch_msg: impl FnOnce() -> String,
) -> io::Result<()> {
    let metadata = open_snapshot(dir, path)?.metadata()?;
    if !metadata.is_file() || registore::FileId::from_metadata(&metadata) != expected {
        return Err(io::Error::other(mismatch_msg()));
    }
    Ok(())
}

fn open_snapshot(dir: &Dir, name: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    dir.open_with(name, &options)
}

fn find_latest_recovery_in(
    dir: &Dir,
    dir_path: &Path,
    path: &str,
    self_pid: u32,
    max_body_bytes: u64,
    is_alive: impl Fn(u32) -> bool,
) -> io::Result<Option<RecoveredFile>> {
    let entries = dir.entries()?;
    let path = FilePath::resolve("", path);
    let mut snapshots = Vec::new();
    let mut best: Option<(u64, Eol, File, u64)> = None;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = Path::new(&name);
        if name.extension() != Some(OsStr::new("rec"))
            || !entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            continue;
        }
        let Ok(mut file) = open_snapshot(dir, name) else {
            continue;
        };
        let Ok(file_meta) = file.metadata() else {
            continue;
        };
        if !file_meta.is_file() {
            continue;
        }
        let Ok((meta, header_total_len)) = read_recovery_header(&mut file) else {
            continue;
        };
        // NEONREC1 headers written before UNC normalization may contain backslashes.
        if meta.pid == self_pid
            || !meta
                .path
                .as_deref()
                .is_some_and(|p| FilePath::resolve("", p) == path)
            || is_alive(meta.pid)
        {
            continue;
        }
        let Some(body_len) = file_meta.len().checked_sub(header_total_len) else {
            continue;
        };
        snapshots.push(encode_cleanup_entry(
            registore::FileId::from_metadata(&file_meta),
            name.as_os_str(),
        ));
        let replace = best
            .as_ref()
            .is_none_or(|(timestamp, ..)| meta.timestamp_secs >= *timestamp);
        if replace {
            best = Some((meta.timestamp_secs, meta.eol, file, body_len));
        }
    }
    let Some((_, eol, mut file, body_len)) = best else {
        return Ok(None);
    };
    check_body_size(body_len, max_body_bytes)?;
    let doc = decode_recovery_body(&mut file, eol, body_len)?;
    let directory = encode_cleanup_entry(registore::FileId::of_dir(dir)?, dir_path.as_os_str());
    snapshots.insert(0, directory);
    let cleanup = RecoveryCleanup::new::<CleanupPlan>(snapshots);
    Ok(Some(RecoveredFile { doc, eol, cleanup }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use format::{MAX_RECOVERY_HEADER_BYTES, REC_MAGIC};

    fn find_latest_recovery_with(
        dir: &Path,
        path: &str,
        self_pid: u32,
        max_body_bytes: u64,
        is_alive: impl Fn(u32) -> bool,
    ) -> io::Result<Option<RecoveredFile>> {
        let directory = open_recovery_directory(dir, false)?;
        find_latest_recovery_in(&directory, dir, path, self_pid, max_body_bytes, is_alive)
    }

    #[test]
    fn cleanup_rejects_a_token_not_issued_by_the_probe() {
        let error = remove_recovery_snapshots(&RecoveryCleanup::new::<()>(Vec::new())).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn cleanup_rejects_a_truncated_frame_before_touching_the_directory() {
        let directory = encode_cleanup_entry([1, 2].into(), OsStr::new("nonexistent-directory"));
        let token = RecoveryCleanup::new::<CleanupPlan>(vec![directory, vec![1]]);
        let error = remove_recovery_snapshots(&token).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn cleanup_entry_preserves_native_non_unicode_names() {
        #[cfg(unix)]
        let name = {
            use std::os::unix::ffi::OsStrExt;
            OsStr::from_bytes(b"\xff.rec").to_owned()
        };
        #[cfg(windows)]
        let name = {
            use std::os::windows::ffi::OsStringExt;
            OsString::from_wide(&[0xd800, 46, 114, 101, 99])
        };
        let id = [123, 456].into();
        assert_eq!(
            decode_cleanup_entry(&encode_cleanup_entry(id, &name)).unwrap(),
            (id, name)
        );
    }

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

    fn private_tempdir() -> tempfile::TempDir {
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        builder.prefix("recovery-").tempdir().unwrap()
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
    fn find_latest_recovery_filters_self_pid_scratch_and_picks_newest_crlf() {
        let dir = private_tempdir();
        let directory = open_recovery_directory(dir.path(), false).unwrap();
        let target_path = "/work/note.txt";

        // Same PID -> ignored.
        write_recovery_file(
            dir.path(),
            500,
            &RecoverySnapshot {
                buffer_id: BufferId(1),
                path: Some(target_path.to_owned()),
                name: "note.txt".to_owned(),
                doc: Doc::from_bytes(b"same-pid"),
                eol: Eol::Lf,
            },
        )
        .unwrap();

        // No path (*scratch*) -> ignored.
        write_recovery_file(
            dir.path(),
            100,
            &RecoverySnapshot {
                buffer_id: BufferId(1),
                path: None,
                name: "*scratch*".to_owned(),
                doc: Doc::from_bytes(b"scratch"),
                eol: Eol::Lf,
            },
        )
        .unwrap();

        // Corrupt .rec -> skipped.
        fs::write(dir.path().join("99-1-deadbeef.rec"), b"BAD").unwrap();

        // Older foreign PID with explicit timestamp 10.
        let older_snap = RecoverySnapshot {
            buffer_id: BufferId(2),
            path: Some(target_path.to_owned()),
            name: "note.txt".to_owned(),
            doc: Doc::from_bytes(b"old"),
            eol: Eol::Lf,
        };
        let older_file = dir
            .path()
            .join(recovery_file_name(101, BufferId(2), Some(target_path)));
        persist_snapshot(
            &directory,
            older_file.file_name().unwrap(),
            &encode_header(101, &older_snap, 10).unwrap(),
            &older_snap,
            None,
        )
        .unwrap();

        // Newer foreign PID with CRLF and explicit timestamp 20.
        let newer_snap = RecoverySnapshot {
            buffer_id: BufferId(3),
            path: Some(target_path.to_owned()),
            name: "note.txt".to_owned(),
            doc: Doc::from_bytes(b"line1\nline2"),
            eol: Eol::Crlf,
        };
        let newer_file = dir
            .path()
            .join(recovery_file_name(102, BufferId(3), Some(target_path)));
        persist_snapshot(
            &directory,
            newer_file.file_name().unwrap(),
            &encode_header(102, &newer_snap, 20).unwrap(),
            &newer_snap,
            None,
        )
        .unwrap();

        let found = find_latest_recovery_with(dir.path(), target_path, 500, u64::MAX, |_| false)
            .unwrap()
            .unwrap();
        let plan = CleanupPlan::from_token(&found.cleanup).unwrap();
        assert_eq!(plan.snapshots.len(), 2);
        for file in [older_file, newer_file] {
            let name = file.file_name().unwrap();
            assert!(plan.snapshots.iter().any(|snapshot| snapshot.name == name));
        }
        assert_eq!(found.doc, Doc::from_bytes(b"line1\nline2"));
        assert_eq!(found.eol, Eol::Crlf);
    }

    #[test]
    fn find_latest_recovery_skips_live_foreign_pid_and_checks_real_process_liveness() {
        assert!(!is_pid_alive(0));
        assert!(is_pid_alive(std::process::id()));

        let mut child = if cfg!(windows) {
            std::process::Command::new("cmd")
                .args(["/C", "exit", "0"])
                .spawn()
                .unwrap()
        } else {
            std::process::Command::new("true").spawn().unwrap()
        };
        let dead_pid = child.id();
        let _ = child.wait().unwrap();
        assert!(!is_pid_alive(dead_pid));

        let dir = private_tempdir();
        let target_path = "/work/shared.txt";

        // Live foreign PID -> must be ignored even though pid != self_pid.
        write_recovery_file(
            dir.path(),
            200,
            &RecoverySnapshot {
                buffer_id: BufferId(1),
                path: Some(target_path.to_owned()),
                name: "shared.txt".to_owned(),
                doc: Doc::from_bytes(b"live-instance"),
                eol: Eol::Lf,
            },
        )
        .unwrap();

        assert!(
            find_latest_recovery_with(dir.path(), target_path, 500, u64::MAX, |pid| pid == 200)
                .unwrap()
                .is_none()
        );

        // Dead foreign PID -> recovered.
        write_recovery_file(
            dir.path(),
            dead_pid,
            &RecoverySnapshot {
                buffer_id: BufferId(2),
                path: Some(target_path.to_owned()),
                name: "shared.txt".to_owned(),
                doc: Doc::from_bytes(b"crashed-instance"),
                eol: Eol::Lf,
            },
        )
        .unwrap();

        let found =
            find_latest_recovery_with(dir.path(), target_path, 500, u64::MAX, |pid| pid == 200)
                .unwrap()
                .unwrap();
        let plan = CleanupPlan::from_token(&found.cleanup).unwrap();
        assert_eq!(plan.snapshots.len(), 1);
        assert_eq!(found.doc, Doc::from_bytes(b"crashed-instance"));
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
        let directory = open_recovery_directory(dir.path(), false).unwrap();
        cleanup_pid_files_in(&directory, 777);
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

    #[test]
    fn recovery_body_rejects_eof_before_measured_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("short.rec");
        fs::write(&path, b"short\r\n").unwrap();
        for eol in [Eol::Lf, Eol::Crlf] {
            let mut file = fs::File::open(&path).unwrap();
            let error = decode_recovery_body(&mut file, eol, 8).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        }
    }

    #[test]
    fn find_latest_recovery_preserves_cr_for_lf_buffers() {
        let dir = private_tempdir();
        let target_path = "/work/lf_with_cr.txt";
        write_recovery_file(
            dir.path(),
            888,
            &RecoverySnapshot {
                buffer_id: BufferId(1),
                path: Some(target_path.to_owned()),
                name: "lf_with_cr.txt".to_owned(),
                doc: Doc::from_bytes(b"a\r\nb"),
                eol: Eol::Lf,
            },
        )
        .unwrap();

        let RecoveredFile { doc, eol, .. } =
            find_latest_recovery_with(dir.path(), target_path, 500, u64::MAX, |_| false)
                .unwrap()
                .unwrap();
        assert_eq!(eol, Eol::Lf);
        assert_eq!(doc, Doc::from_bytes(b"a\r\nb"));
    }

    #[test]
    fn find_latest_recovery_reports_an_oversized_newest_match() {
        let dir = private_tempdir();
        let directory = open_recovery_directory(dir.path(), false).unwrap();
        let target_path = "/work/note.txt";

        // Unmatched path with a large body and an oversized header file must both be skipped cleanly.
        let other_snap = RecoverySnapshot {
            buffer_id: BufferId(1),
            path: Some("/work/other.txt".to_owned()),
            name: "other.txt".to_owned(),
            doc: Doc::from_bytes(b"0123456789abcdef"),
            eol: Eol::Lf,
        };
        write_recovery_file(dir.path(), 100, &other_snap).unwrap();

        let mut bad_hdr = Vec::from(REC_MAGIC.as_slice());
        bad_hdr.extend_from_slice(&(u32::MAX).to_le_bytes());
        fs::write(dir.path().join("101-1-00.rec"), bad_hdr).unwrap();

        // An oversized matching body must be reported without decoding it.
        let big_snap = RecoverySnapshot {
            buffer_id: BufferId(2),
            path: Some(target_path.to_owned()),
            name: "note.txt".to_owned(),
            doc: Doc::from_bytes(b"0123456789"),
            eol: Eol::Lf,
        };
        let big_file = dir
            .path()
            .join(recovery_file_name(102, BufferId(2), Some(target_path)));
        persist_snapshot(
            &directory,
            big_file.file_name().unwrap(),
            &encode_header(102, &big_snap, 50).unwrap(),
            &big_snap,
            None,
        )
        .unwrap();

        // An older valid snapshot must not hide the most recent backup's error.
        let small_snap = RecoverySnapshot {
            buffer_id: BufferId(3),
            path: Some(target_path.to_owned()),
            name: "note.txt".to_owned(),
            doc: Doc::from_bytes(b"good"),
            eol: Eol::Lf,
        };
        let small_file = dir
            .path()
            .join(recovery_file_name(103, BufferId(3), Some(target_path)));
        persist_snapshot(
            &directory,
            small_file.file_name().unwrap(),
            &encode_header(103, &small_snap, 10).unwrap(),
            &small_snap,
            None,
        )
        .unwrap();

        let error =
            find_latest_recovery_with(dir.path(), target_path, 500, 5, |_| false).unwrap_err();
        assert!(error.to_string().contains("recovery body exceeds 5 bytes"));
        assert!(big_file.exists());

        fs::remove_file(big_file).unwrap();
        let RecoveredFile { cleanup, doc, .. } =
            find_latest_recovery_with(dir.path(), target_path, 500, 5, |_| false)
                .unwrap()
                .unwrap();
        let plan = CleanupPlan::from_token(&cleanup).unwrap();
        assert_eq!(plan.snapshots.len(), 1);
        assert_eq!(plan.snapshots[0].name, small_file.file_name().unwrap());
        assert_eq!(doc, Doc::from_bytes(b"good"));
    }

    #[test]
    fn legacy_unc_recovery_header_matches_normalized_path() {
        let dir = private_tempdir();
        let snap = RecoverySnapshot {
            buffer_id: BufferId(1),
            path: Some(r"\\server\share/note.txt".to_owned()),
            name: "note.txt".to_owned(),
            doc: Doc::from_bytes(b"edited\n"),
            eol: Eol::Crlf,
        };
        let artifact = write_recovery_file(dir.path(), 100, &snap).unwrap();
        let RecoveredFile { cleanup, doc, .. } =
            find_latest_recovery_with(dir.path(), "//server/share/note.txt", 500, 8, |_| false)
                .unwrap()
                .unwrap();
        let plan = CleanupPlan::from_token(&cleanup).unwrap();
        assert_eq!(plan.snapshots.len(), 1);
        assert_eq!(plan.snapshots[0].name, artifact.file_name().unwrap());
        assert_eq!(doc, snap.doc);
        assert_eq!(encoded_body_len(&snap), 8);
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

    #[cfg(unix)]
    #[test]
    fn directory_replacement_does_not_redirect_the_worker_or_probe() {
        use std::os::unix::fs::symlink;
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
            find_latest_recovery_in(&worker.directory, &path, target, 9003, 100, |_| false)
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

    #[test]
    fn staged_cleanup_preserves_an_entry_that_does_not_match() {
        let directory = private_tempdir();
        let dir = open_recovery_directory(directory.path(), false).unwrap();
        let (_, stage) = create_cleanup_stage(&dir).unwrap();
        let name = Path::new("staged.rec");
        stage.write(name, b"keep this").unwrap();
        let id = registore::FileId::from_metadata(
            &open_snapshot(&stage, name).unwrap().metadata().unwrap(),
        );
        let raw: [u64; 2] = id.into();
        let other_id = registore::FileId::from([raw[0], raw[1] ^ 1]);
        assert!(delete_staged_snapshot(&stage, name, other_id).is_err());
        assert_eq!(stage.read(name).unwrap(), b"keep this");
        delete_staged_snapshot(&stage, name, id).unwrap();
        stage.remove_open_dir().unwrap();
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn probe_skips_non_regular_snapshots() {
        use std::os::unix::fs::symlink;

        let dir = private_tempdir();
        let other_dir = private_tempdir();
        let target = "/work/note.txt";
        let snapshot = write_recovery_file(
            other_dir.path(),
            100,
            &RecoverySnapshot {
                buffer_id: BufferId(1),
                path: Some(target.to_owned()),
                name: "note.txt".to_owned(),
                doc: Doc::from_bytes(b"outside of recovery directory"),
                eol: Eol::Lf,
            },
        )
        .unwrap();
        symlink(snapshot, dir.path().join("link.rec")).unwrap();
        fs::create_dir(dir.path().join("directory.rec")).unwrap();
        let found = find_latest_recovery_with(dir.path(), target, 500, 100, |_| false).unwrap();
        assert!(found.is_none());
    }
}
