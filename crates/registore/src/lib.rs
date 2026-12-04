//! Single-pass, buffered file persistence with atomic replacement.
#![deny(unsafe_op_in_unsafe_fn)]

mod destination;
#[cfg(test)]
mod persistence_tests;
mod stage;
#[cfg(windows)]
mod windows;

pub use destination::{DestinationMatch, SaveDestination, persist_checked};

use cap_fs_ext::MetadataExt;
#[cfg(not(target_os = "linux"))]
use cap_std::ambient_authority;
use cap_std::fs::Dir;
use std::ffi::{OsStr, OsString};
#[cfg(target_os = "linux")]
use std::fs::File;
use std::fs::Permissions;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static UNIQUE_NAME_SEQ: AtomicU64 = AtomicU64::new(1);

/// Opens a parent directory handle. On Linux, `O_PATH` also supports musl and directories
/// with search and write permissions but no read permission.
fn open_ambient_dir(path: &Path) -> io::Result<Dir> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{Mode, OFlags, open};
        let fd = open(
            path,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Dir::from_std_file(File::from(fd)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Dir::open_ambient_dir(path, ambient_authority())
    }
}

pub fn non_empty_parent(path: &Path) -> Option<&Path> {
    path.parent().map(|p| {
        if p.as_os_str().is_empty() {
            Path::new(".")
        } else {
            p
        }
    })
}

pub fn meta_id(metadata: &cap_std::fs::Metadata) -> [u64; 2] {
    [metadata.dev(), metadata.ino()]
}

pub fn dir_id(dir: &Dir) -> io::Result<[u64; 2]> {
    Ok(meta_id(&dir.dir_metadata()?))
}

fn path_dir_id(path: &Path) -> io::Result<[u64; 2]> {
    dir_id(&open_ambient_dir(path)?)
}

fn check_visited_parent(path: &Path, expected: [u64; 2]) -> io::Result<()> {
    if path_dir_id(path)? != expected {
        return Err(io::Error::other("save directory changed"));
    }
    Ok(())
}

/// Opens the parent and prepares permissions, an optional replacement basename and a check.
/// Both the parent identity and the caller's check must pass on each side of replacement.
fn persist_with<C: Fn(&Dir) -> io::Result<()>>(
    path: &Path,
    prepare: impl FnOnce(&Dir) -> io::Result<(Option<Permissions>, Option<OsString>, C)>,
    write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<Option<cap_std::fs::Metadata>> {
    let missing_directory =
        || io::Error::new(io::ErrorKind::NotFound, "target directory is missing");
    let parent = non_empty_parent(path).ok_or_else(missing_directory)?;
    let name = path.file_name().ok_or_else(missing_directory)?;
    let directory = open_ambient_dir(parent)?;
    let (permissions, replacement_name, check_destination) = prepare(&directory)?;
    let name = replacement_name.as_deref().unwrap_or(name);
    let expected = dir_id(&directory)?;
    let check = || {
        check_visited_parent(parent, expected)?;
        check_destination(&directory)
    };
    persist(&directory, name, permissions, Some(&check), write)?;
    Ok(directory.metadata(name).ok())
}

/// Tries exclusive creation of a process- and sequence-specific staging entry.
pub fn retry_unique_name<T>(
    mut make_name: impl FnMut(u32, u64) -> String,
    mut try_create: impl FnMut(&str) -> io::Result<T>,
) -> io::Result<(String, T)> {
    let pid = std::process::id();
    let mut attempts = 0usize;
    loop {
        let seq = UNIQUE_NAME_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = make_name(pid, seq);
        match try_create(&candidate) {
            Ok(val) => return Ok((candidate, val)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempts < 64 => {
                attempts += 1;
            }
            Err(e) => return Err(e),
        }
    }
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
    if Path::new(name).file_name() != Some(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a staging destination basename",
        ));
    }
    stage::replace(parent, name, permissions, check_commit, write)
}
