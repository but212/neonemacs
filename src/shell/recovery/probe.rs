//! Orphan `.rec` snapshot discovery, PID liveness checks, and body decoding (`I-66`).

use super::cleanup::CleanupPlan;
use super::dir::RecoveryDir;
use super::format::{MAX_RECOVERY_BODY_BYTES, check_body_size, read_recovery_header};
use crate::core::effect::RecoveredFile;
use crate::core::{Doc, DocBuilder, Eol, EolStreamDecoder, FilePath};
use crate::shell::file;
use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::Path;

/// Finds and decodes the newest matching orphan `.rec` in `dir`, excluding `self_pid` and live
/// PIDs, and records the identities of matching snapshots for later cleanup.
///
/// # Errors
/// Reports unsafe directories, scan errors and an unreadable or oversized body in the newest
/// matching snapshot. A missing directory has no snapshots.
pub(in crate::shell) fn probe_directory(
    dir: &Path,
    path: &str,
    self_pid: u32,
    migrate_legacy: bool,
) -> io::Result<Option<RecoveredFile>> {
    match RecoveryDir::open(dir.to_path_buf(), migrate_legacy) {
        Ok(directory) => find_latest_recovery_in(
            &directory,
            path,
            self_pid,
            MAX_RECOVERY_BODY_BYTES,
            is_pid_alive,
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn find_latest_recovery_in(
    dir: &RecoveryDir,
    path: &str,
    self_pid: u32,
    max_body_bytes: u64,
    is_alive: impl Fn(u32) -> bool,
) -> io::Result<Option<RecoveredFile>> {
    let entries = dir.dir().entries()?;
    let path = FilePath::resolve("", path);
    let mut snapshots = Vec::new();
    let mut best: Option<(u64, Eol, cap_std::fs::File, u64)> = None;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name_path = Path::new(&name);
        if name_path.extension() != Some(OsStr::new("rec"))
            || !entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            continue;
        }
        let Ok(mut file) = dir.open_snapshot(name_path) else {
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
        snapshots.push((registore::FileId::from_metadata(&file_meta), name));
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
    let cleanup = CleanupPlan::build_token(dir, &snapshots);
    Ok(Some(RecoveredFile { doc, eol, cleanup }))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::BufferId;
    use crate::shell::recovery::dir::private_tempdir;
    use crate::shell::recovery::format::{
        REC_MAGIC, RecoverySnapshot, encode_header, encoded_body_len, recovery_file_name,
    };
    use crate::shell::recovery::worker::{persist_snapshot, write_recovery_file};
    use std::fs;

    fn find_latest_recovery_with(
        dir: &Path,
        path: &str,
        self_pid: u32,
        max_body_bytes: u64,
        is_alive: impl Fn(u32) -> bool,
    ) -> io::Result<Option<RecoveredFile>> {
        let directory = RecoveryDir::open(dir.to_path_buf(), false)?;
        find_latest_recovery_in(&directory, path, self_pid, max_body_bytes, is_alive)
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
    fn find_latest_recovery_filters_self_pid_scratch_and_picks_newest_crlf() {
        let dir = private_tempdir();
        let directory = RecoveryDir::open(dir.path().to_path_buf(), false).unwrap();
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
            directory.dir(),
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
            directory.dir(),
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

        let dead_pid = crate::shell::dead_pid();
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
        let directory = RecoveryDir::open(dir.path().to_path_buf(), false).unwrap();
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
            directory.dir(),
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
            directory.dir(),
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
