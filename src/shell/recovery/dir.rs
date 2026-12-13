//! Validated recovery directory and snapshot file-handle boundary (`I-62`, `I-66`).

use crate::shell::xdg_env_path;
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, File, OpenOptions};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Resolves `$XDG_STATE_HOME/neonemacs/recovery` (or `~/.local/state/neonemacs/recovery`).
#[must_use]
pub fn recovery_dir() -> Option<PathBuf> {
    xdg_env_path("XDG_STATE_HOME", &[".local", "state"], "recovery")
}

/// Validated recovery directory handle paired with its configured path and file identity (`I-66`).
pub(super) struct RecoveryDir {
    path: PathBuf,
    dir: Dir,
    id: registore::FileId,
}

impl RecoveryDir {
    /// Opens an existing recovery directory after verifying ownership, permissions, and no symlinks.
    pub(super) fn open(path: PathBuf, migrate_legacy: bool) -> io::Result<Self> {
        let dir = open_recovery_directory(&path, migrate_legacy)?;
        let id = registore::FileId::of_dir(&dir)?;
        Ok(Self { path, dir, id })
    }

    /// Creates the recovery directory if missing (private `0o700` on Unix) and opens it.
    pub(super) fn create_and_open(path: PathBuf, migrate_legacy: bool) -> io::Result<Self> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path)?;
        Self::open(path, migrate_legacy)
    }

    /// Clones the underlying directory handle while preserving the recorded path and identity.
    pub(super) fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            path: self.path.clone(),
            dir: self.dir.try_clone()?,
            id: self.id,
        })
    }

    pub(super) fn dir(&self) -> &Dir {
        &self.dir
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn id(&self) -> registore::FileId {
        self.id
    }

    /// Re-opens `self.path` and verifies it still refers to the same directory identity.
    pub(super) fn reopen_verified(&self) -> io::Result<Dir> {
        reopen_same_directory(&self.path, self.id)
    }

    /// Opens a snapshot file inside this directory without following symlinks.
    pub(super) fn open_snapshot(&self, name: &Path) -> io::Result<File> {
        open_snapshot_in(&self.dir, name)
    }
}

pub(super) fn open_recovery_directory(dir: &Path, migrate_legacy: bool) -> io::Result<Dir> {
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
        use cap_fs_ext::DirExt;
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

pub(super) fn reopen_same_directory(path: &Path, expected: registore::FileId) -> io::Result<Dir> {
    let dir = open_recovery_directory(path, false)?;
    if registore::FileId::of_dir(&dir)? != expected {
        return Err(io::Error::other("recovery directory changed"));
    }
    Ok(dir)
}

pub(super) fn open_snapshot_in(dir: &Dir, name: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    dir.open_with(name, &options)
}

pub(super) fn verify_snapshot_id(
    dir: &Dir,
    path: &Path,
    expected: registore::FileId,
    mismatch_msg: impl FnOnce() -> String,
) -> io::Result<()> {
    let metadata = open_snapshot_in(dir, path)?.metadata()?;
    if !metadata.is_file() || registore::FileId::from_metadata(&metadata) != expected {
        return Err(io::Error::other(mismatch_msg()));
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn private_tempdir() -> tempfile::TempDir {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.prefix("recovery-").tempdir().unwrap()
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::*;

    #[cfg(unix)]
    #[test]
    fn open_rejects_shared_and_symlinked_directories_without_chmod() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let base = tempfile::tempdir().unwrap();
        let shared = base.path().join("shared");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o750)).unwrap();
        let link = base.path().join("recovery");
        symlink(&shared, &link).unwrap();

        assert!(RecoveryDir::open(shared.clone(), false).is_err());
        assert!(RecoveryDir::open(link.clone(), false).is_err());
        assert!(RecoveryDir::open(link.join("."), true).is_err());
        assert_eq!(
            fs::metadata(&shared).unwrap().permissions().mode() & 0o777,
            0o750
        );

        fs::set_permissions(&shared, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(RecoveryDir::open(link.join("."), false).is_err());
        assert!(RecoveryDir::open(link, false).is_err());
        assert!(RecoveryDir::open(shared, false).is_ok());
    }
}
