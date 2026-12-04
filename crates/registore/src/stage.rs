//! Shared staging lifecycle; only the filesystem operations differ by platform.

use crate::retry_unique_name;
use cap_std::fs::{Dir, OpenOptions};
use std::ffi::OsStr;
#[cfg(not(windows))]
use std::ffi::OsString;
use std::fs::{File, Permissions};
use std::io::{self, BufWriter, Write};
use std::path::Path;

pub(crate) fn validate_basename(name: &OsStr) -> io::Result<()> {
    if Path::new(name).file_name() != Some(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a staging destination basename",
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        // A native relative rename must not turn a Win32-normalized path into a different entry.
        let printable = name.to_string_lossy();
        let stem = printable
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end_matches(' ')
            .to_ascii_uppercase();
        let reserved = matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|n| {
                matches!(
                    n,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            });
        if printable.contains(['\\', '/', ':', '\0'])
            || printable.ends_with([' ', '.'])
            || reserved
            || name.encode_wide().count() > 32_767
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an unambiguous Windows basename",
            ));
        }
    }
    Ok(())
}

/// Writes a new file and atomically replaces `name` in `parent`.
/// The caller's check runs immediately before and after replacement. An error from the
/// second check means the replacement already happened; it does not roll back the write.
pub fn persist(
    parent: &Dir,
    name: &OsStr,
    permissions: Option<Permissions>,
    check_commit: Option<&dyn Fn() -> io::Result<()>>,
    write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<()> {
    validate_basename(name)?;
    let (_temporary, mut staged) = retry_unique_name(
        |pid, seq| format!(".{}.{pid}_{seq}.tmp", name.to_string_lossy()),
        |candidate| {
            let candidate = candidate.as_ref();
            #[cfg(windows)]
            validate_basename(candidate)?;
            StagedFile::create(
                parent,
                candidate,
                #[cfg(unix)]
                permissions.as_ref(),
            )
        },
    )?;
    {
        let mut writer = BufWriter::with_capacity(64 * 1024, &mut staged.file);
        write(&mut writer)?;
        writer.flush()?;
        writer.get_ref().sync_data()?;
        if let Some(perms) = permissions {
            let _ = writer.get_ref().set_permissions(perms);
        }
    }
    if let Some(check) = check_commit {
        check()?;
    }
    staged.commit(name)?;

    // Do not abort after a successful replacement, even if the second check rejects it.
    if let Some(check) = check_commit {
        check()?;
    }
    if let Ok(dir) = parent.open(".") {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Staging handle with exclusive creation, atomic replacement, and cleanup on drop.
struct StagedFile<'a> {
    file: File,
    parent: &'a Dir,
    #[cfg(not(windows))]
    temp_name: OsString,
    committed: bool,
}

impl<'a> StagedFile<'a> {
    fn create(
        parent: &'a Dir,
        name: &OsStr,
        #[cfg(unix)] permissions: Option<&Permissions>,
    ) -> io::Result<Self> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(windows)]
        {
            use cap_std::fs::OpenOptionsExt as _;
            use windows_sys::Win32::Foundation::GENERIC_WRITE;
            use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_SHARE_READ};
            opts.access_mode(GENERIC_WRITE | DELETE)
                .share_mode(FILE_SHARE_READ);
        }
        #[cfg(unix)]
        if let Some(perms) = permissions {
            use cap_std::fs::OpenOptionsExt as _;
            use std::os::unix::fs::PermissionsExt as _;
            opts.mode(perms.mode());
        }
        let file = parent.open_with(name, &opts)?.into_std();
        Ok(Self {
            file,
            parent,
            #[cfg(not(windows))]
            temp_name: name.to_os_string(),
            committed: false,
        })
    }

    fn commit(mut self, name: &OsStr) -> io::Result<()> {
        #[cfg(not(windows))]
        self.parent.rename(&self.temp_name, self.parent, name)?;

        #[cfg(windows)]
        {
            use std::mem::{offset_of, size_of};
            use std::os::windows::ffi::OsStrExt as _;
            use std::os::windows::io::AsRawHandle as _;
            use windows_sys::Wdk::Storage::FileSystem::{
                FILE_RENAME_INFORMATION, FileRenameInformation, NtSetInformationFile,
            };
            use windows_sys::Win32::Foundation::RtlNtStatusToDosError;
            use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

            let name: Vec<u16> = name.encode_wide().collect();
            let name_bytes = size_of::<u16>() * name.len();
            let size = (offset_of!(FILE_RENAME_INFORMATION, FileName) + name_bytes)
                .max(size_of::<FILE_RENAME_INFORMATION>());
            // Allocate zeroed, pointer-aligned storage for the C header and inline UTF-16 name.
            let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
            let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
            // SAFETY: `IO_STATUS_BLOCK` is a C POD struct of status/pointer and `usize` fields.
            let mut status: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
            // SAFETY: All fields are in the aligned allocation; its inline name holds exactly
            // name_bytes of initialized UTF-16. The two handles are live throughout the call.
            // `StagedFile::create` opens a synchronous file (no OVERLAPPED flag), so the kernel
            // finishes the request before returning and cannot retain the in/out pointers.
            let code = unsafe {
                (*info).Anonymous.ReplaceIfExists = 1;
                (*info).RootDirectory = self.parent.as_raw_handle();
                (*info).FileNameLength = u32::try_from(name_bytes).unwrap();
                info.cast::<u8>()
                    .add(offset_of!(FILE_RENAME_INFORMATION, FileName))
                    .cast::<u16>()
                    .copy_from_nonoverlapping(name.as_ptr(), name.len());
                NtSetInformationFile(
                    self.file.as_raw_handle(),
                    &mut status,
                    info.cast(),
                    u32::try_from(size).unwrap(),
                    FileRenameInformation,
                )
            };
            if code < 0 {
                // SAFETY: This converts a status value and takes no pointers or handles.
                let error = unsafe { RtlNtStatusToDosError(code) };
                return Err(io::Error::from_raw_os_error(error.cast_signed()));
            }
        }

        self.committed = true;
        Ok(())
    }
}

impl Drop for StagedFile<'_> {
    #[cfg_attr(windows, allow(clippy::permissions_set_readonly_false))]
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        #[cfg(not(windows))]
        {
            let _ = self.parent.remove_file(&self.temp_name);
        }
        #[cfg(windows)]
        {
            use std::mem::size_of;
            use std::os::windows::io::AsRawHandle as _;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
            };

            // Windows can refuse to delete a read-only staging file. Change its permissions
            // through the same handle, never through the (possibly obsolete) name.
            if let Ok(meta) = self.file.metadata() {
                let mut permissions = meta.permissions();
                if permissions.readonly() {
                    permissions.set_readonly(false);
                    let _ = self.file.set_permissions(permissions);
                }
            }
            let disposition = FILE_DISPOSITION_INFO { DeleteFile: 1 };
            // SAFETY: The live handle owns DELETE access and the initialized input structure
            // stays in scope until the synchronous call returns.
            unsafe {
                SetFileInformationByHandle(
                    self.file.as_raw_handle(),
                    FileDispositionInfo,
                    (&raw const disposition).cast(),
                    u32::try_from(size_of::<FILE_DISPOSITION_INFO>()).unwrap(),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::open_ambient_dir;
    use cap_std::ambient_authority;
    use std::fs;
    #[cfg(windows)]
    use std::fs::DirEntry;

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
                let candidate = candidate.as_ref();
                validate_basename(candidate).unwrap();
                StagedFile::create(
                    &parent,
                    candidate,
                    #[cfg(unix)]
                    None,
                )
            },
        )
        .unwrap();
        let stale = stale.unwrap();
        assert_ne!(dir.path().join(name), stale);
        assert_eq!(fs::read(stale).unwrap(), b"stale orphan bytes");
    }

    #[cfg(windows)]
    #[test]
    fn staged_file_cannot_be_replaced_before_commit_or_failure_cleanup() {
        for cancel in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("note.txt");
            fs::write(&target, b"old").unwrap();
            let parent = open_ambient_dir(dir.path()).unwrap();
            let checks = std::cell::Cell::new(0);
            let check = || {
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
            let result = persist(
                &parent,
                OsStr::new("note.txt"),
                None,
                Some(&check),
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
        let parent = open_ambient_dir(dir.path()).unwrap();
        let staging = std::cell::OnceCell::<PathBuf>::new();
        let check = || {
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
        let result = persist(
            &parent,
            OsStr::new("note.txt"),
            None,
            Some(&check),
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
        let expected = crate::FileId::of_dir(&parent).unwrap();
        let result = persist(
            &parent,
            OsStr::new("note.txt"),
            None,
            Some(&|| {
                if crate::FileId::of_dir(&open_ambient_dir(&original)?)? != expected {
                    return Err(io::Error::other("save directory changed"));
                }
                Ok(())
            }),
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

        let parent = open_ambient_dir(dir.path()).unwrap();
        let err = persist(
            &parent,
            OsStr::new("readonly.txt"),
            Some(perms),
            None,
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
}
