//! Opaque cleanup-token codec (`I-39`) and staged snapshot deletion (`I-42`).

use super::dir::{RecoveryDir, reopen_same_directory, verify_snapshot_id};
use super::format::is_recovery_file_name;
use crate::core::effect::RecoveryCleanup;
use cap_fs_ext::DirExt;
use cap_std::fs::{Dir, DirBuilder};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

pub(super) struct CleanupPlan {
    directory: PathBuf,
    directory_id: registore::FileId,
    pub(super) snapshots: Vec<RecoverySnapshotRef>,
}

pub(super) struct RecoverySnapshotRef {
    pub(super) name: OsString,
    pub(super) file_id: registore::FileId,
}

impl CleanupPlan {
    /// Encodes the probed directory and matching snapshot identities into an opaque `I-39` token.
    pub(super) fn build_token(
        dir: &RecoveryDir,
        snapshots: &[RecoverySnapshotRef],
    ) -> RecoveryCleanup {
        let mut frames = Vec::with_capacity(1 + snapshots.len());
        frames.push(encode_cleanup_entry(dir.id(), dir.path().as_os_str()));
        for snapshot in snapshots {
            frames.push(encode_cleanup_entry(
                snapshot.file_id,
                snapshot.name.as_os_str(),
            ));
        }
        RecoveryCleanup::new::<Self>(frames)
    }

    pub(super) fn from_token(token: &RecoveryCleanup) -> io::Result<Self> {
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
pub(in crate::shell) fn remove_recovery_snapshots(cleanup: &RecoveryCleanup) -> io::Result<()> {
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
    if path.file_name() != Some(name) || !is_recovery_file_name(path) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::recovery::dir::{open_snapshot_in, private_tempdir};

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
    fn staged_cleanup_preserves_an_entry_that_does_not_match() {
        let directory = private_tempdir();
        let dir = RecoveryDir::open(directory.path().to_path_buf(), false).unwrap();
        let (_, stage) = create_cleanup_stage(dir.dir()).unwrap();
        let name = Path::new("staged.rec");
        stage.write(name, b"keep this").unwrap();
        let id = registore::FileId::from_metadata(
            &open_snapshot_in(&stage, name).unwrap().metadata().unwrap(),
        );
        let raw: [u64; 2] = id.into();
        let other_id = registore::FileId::from([raw[0], raw[1] ^ 1]);
        assert!(delete_staged_snapshot(&stage, name, other_id).is_err());
        assert_eq!(stage.read(name).unwrap(), b"keep this");
        delete_staged_snapshot(&stage, name, id).unwrap();
        stage.remove_open_dir().unwrap();
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}
