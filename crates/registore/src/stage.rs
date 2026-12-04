//! Shared staging lifecycle; only the filesystem operations differ by platform.

use crate::retry_unique_name;
use cap_std::fs::Dir;
#[cfg(not(windows))]
use cap_std::fs::OpenOptions;
use std::ffi::OsStr;
use std::fs::{File, Permissions};
use std::io::{self, BufWriter, Write};

pub(super) fn replace(
    parent: &Dir,
    name: &OsStr,
    permissions: Option<Permissions>,
    check_commit: Option<&dyn Fn() -> io::Result<()>>,
    write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<()> {
    let (_temporary, mut staged) = retry_unique_name(
        |pid, seq| format!(".{}.{pid}_{seq}.tmp", name.to_string_lossy()),
        |candidate| open(parent, candidate, permissions.as_ref()),
    )?;
    #[cfg(windows)]
    let file = &mut staged.file;
    #[cfg(not(windows))]
    let file = &mut staged;
    let written = write_staging(file, permissions, write);
    // Windows must retain the handle through the check and into commit or abort.
    #[cfg(not(windows))]
    drop(staged);
    let check = || check_commit.map_or(Ok(()), |check| check());
    let checked = written.and_then(|()| check());
    #[cfg(windows)]
    checked.and_then(|()| staged.commit(parent, name))?;
    #[cfg(not(windows))]
    {
        let result = checked.and_then(|()| parent.rename(&_temporary, parent, name));
        if result.is_err() {
            let _ = parent.remove_file(&_temporary);
        }
        result?;
    }

    // Do not abort after a successful replacement, even if the second check rejects it.
    check()?;
    if let Ok(dir) = parent.open(".") {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn write_staging(
    file: &mut File,
    permissions: Option<Permissions>,
    write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<()> {
    let mut writer = BufWriter::with_capacity(64 * 1024, file);
    write(&mut writer)?;
    writer.flush()?;
    writer.get_ref().sync_data()?;
    if let Some(perms) = permissions {
        let _ = writer.get_ref().set_permissions(perms);
    }
    Ok(())
}

#[cfg(windows)]
fn open(
    parent: &Dir,
    name: &str,
    _: Option<&Permissions>,
) -> io::Result<crate::windows::StagedFile> {
    crate::windows::StagedFile::create(parent, name.as_ref())
}

#[cfg(not(windows))]
fn open(dir: &Dir, name: &str, _permissions: Option<&Permissions>) -> io::Result<File> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use cap_std::ambient_authority;
    use std::fs;

    #[test]
    fn skips_stale_tmp_file_on_seq_collision() {
        let dir = tempfile::tempdir().unwrap();
        let parent = Dir::open_ambient_dir(dir.path(), ambient_authority()).unwrap();
        let mut stale = None;
        let (name, _stage) = retry_unique_name(
            |pid, seq| format!(".note.txt.{pid}_{seq}.tmp"),
            |candidate| {
                if stale.is_none() {
                    // Occupy the actual first candidate, independent of other tests' writes.
                    let path = dir.path().join(candidate);
                    fs::write(&path, b"stale orphan bytes")?;
                    stale = Some(path);
                }
                open(&parent, candidate, None)
            },
        )
        .unwrap();
        let stale = stale.unwrap();
        assert_ne!(dir.path().join(name), stale);
        assert_eq!(fs::read(stale).unwrap(), b"stale orphan bytes");
    }
}
