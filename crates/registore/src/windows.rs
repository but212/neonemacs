//! Windows file staging whose commit and abort act on the opened file, not its name.
use cap_std::fs::{Dir, OpenOptions, OpenOptionsExt as _};
use std::borrow::Cow;
use std::ffi::{OsStr, OsString, c_void};
use std::fs::File;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::windows::io::AsRawHandle as _;
use std::path::{Component, Path, Prefix};
use windows_sys::Win32::Foundation::{GENERIC_WRITE, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_DISPOSITION_INFO, FILE_SHARE_READ, FileDispositionInfo, SetFileInformationByHandle,
};

#[repr(C)]
struct RenameInformation {
    replace: u32,
    root: HANDLE,
    name_length: u32,
    name: [u16; 0],
}

#[repr(C)]
struct IoStatusBlock {
    status_or_pointer: usize,
    information: usize,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtSetInformationFile(
        file: HANDLE,
        status: *mut IoStatusBlock,
        information: *const c_void,
        length: u32,
        class: u32,
    ) -> i32;
    fn RtlNtStatusToDosError(status: i32) -> u32;
}

/// Exclusively created, synchronous file with delete sharing denied until commit or abort.
/// Dropping it without committing requests deletion on the original handle.
pub(super) struct StagedFile {
    pub(super) file: File,
    committed: bool,
}

impl StagedFile {
    pub(super) fn create(parent: &Dir, name: &OsStr) -> io::Result<Self> {
        let name = basename(name)?;
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .access_mode(GENERIC_WRITE | DELETE)
            .share_mode(FILE_SHARE_READ);
        let file = parent.open_with(name, &options)?.into_std();
        Ok(Self {
            file,
            committed: false,
        })
    }

    /// Atomically renames the opened staging file to a basename in the opened parent.
    pub(super) fn commit(mut self, parent: &Dir, name: &OsStr) -> io::Result<()> {
        let name: Vec<u16> = basename(name)?.encode_wide().collect();
        let name_bytes = size_of::<u16>() * name.len();
        let size =
            (offset_of!(RenameInformation, name) + name_bytes).max(size_of::<RenameInformation>());
        // Allocate zeroed, pointer-aligned storage for the C header and inline UTF-16 name.
        let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
        let info = buffer.as_mut_ptr().cast::<RenameInformation>();
        let mut status = IoStatusBlock {
            status_or_pointer: 0,
            information: 0,
        };
        const FILE_RENAME_INFORMATION: u32 = 10;
        // SAFETY: All fields are in the aligned allocation; its inline name holds exactly
        // name_bytes of initialized UTF-16. The two handles are live throughout the call.
        // `create` opens a synchronous file (no OVERLAPPED flag), so the kernel finishes
        // the request before returning and cannot retain the in/out pointers.
        let code = unsafe {
            (*info).replace = 1;
            (*info).root = parent.as_raw_handle();
            (*info).name_length = u32::try_from(name_bytes).unwrap();
            info.cast::<u8>()
                .add(offset_of!(RenameInformation, name))
                .cast::<u16>()
                .copy_from_nonoverlapping(name.as_ptr(), name.len());
            NtSetInformationFile(
                self.file.as_raw_handle(),
                &mut status,
                info.cast(),
                u32::try_from(size).unwrap(),
                FILE_RENAME_INFORMATION,
            )
        };
        if code < 0 {
            // SAFETY: This converts a status value and takes no pointers or handles.
            let error = unsafe { RtlNtStatusToDosError(code) };
            return Err(io::Error::from_raw_os_error(error.cast_signed()));
        }
        self.committed = true;
        Ok(())
    }
}

impl Drop for StagedFile {
    #[allow(clippy::permissions_set_readonly_false)] // This crate only compiles on Windows.
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        // Windows can refuse to delete a read-only staging file. Change its permissions
        // through the same handle, never through the (possibly obsolete) name.
        if let Ok(meta) = self.file.metadata() {
            let mut permissions = meta.permissions();
            if permissions.readonly() {
                permissions.set_readonly(false);
                let _ = self.file.set_permissions(permissions);
            }
        }
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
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

/// Preserve Win32's final-component spelling when there is no existing entry to resolve.
pub(super) fn missing_basename<'a>(path: &Path, name: &'a OsStr) -> io::Result<Cow<'a, OsStr>> {
    if !name.as_encoded_bytes().ends_with(b".") && !name.as_encoded_bytes().ends_with(b" ")
        || matches!(path.components().next(), Some(Component::Prefix(prefix))
            if prefix.kind().is_verbatim() || matches!(prefix.kind(), Prefix::DeviceNS(_)))
    {
        return Ok(Cow::Borrowed(name));
    }
    let mut wide: Vec<u16> = name.encode_wide().collect();
    while matches!(wide.last(), Some(0x20 | 0x2e)) {
        wide.pop();
    }
    let normalized = OsString::from_wide(&wide);
    basename(&normalized)?;
    Ok(Cow::Owned(normalized))
}

fn basename(name: &OsStr) -> io::Result<&OsStr> {
    let path = Path::new(name);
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
    if path.file_name() != Some(name)
        || printable.contains(['\\', '/', ':', '\0'])
        || printable.ends_with([' ', '.'])
        || reserved
        || name.encode_wide().count() > 32_767
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an unambiguous Windows basename",
        ));
    }
    Ok(name)
}
