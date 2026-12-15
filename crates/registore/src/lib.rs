//! Single-pass, buffered file persistence with atomic replacement and bounded chunked reads.
#![deny(unsafe_op_in_unsafe_fn)]

mod destination;
mod read;
mod stage;

pub use destination::{
    DestinationMatch, DestinationUncertainty, ParentPolicy, SaveDestination, persist_checked,
};
pub use read::{BoundedRead, read_bounded, read_chunks};
pub use stage::persist;

use cap_fs_ext::MetadataExt;
#[cfg(not(target_os = "linux"))]
use cap_std::ambient_authority;
use cap_std::fs::Dir;
#[cfg(target_os = "linux")]
use std::fs::File;
use std::io;
use std::path::Path;

/// Opaque device and inode identifier for a file or directory.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FileId {
    dev: u64,
    ino: u64,
}

impl FileId {
    pub fn from_metadata(metadata: &cap_std::fs::Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
        }
    }

    pub fn of_dir(dir: &Dir) -> io::Result<Self> {
        Ok(Self::from_metadata(&dir.dir_metadata()?))
    }
}

impl From<[u64; 2]> for FileId {
    fn from([dev, ino]: [u64; 2]) -> Self {
        Self { dev, ino }
    }
}

impl From<FileId> for [u64; 2] {
    fn from(id: FileId) -> Self {
        [id.dev, id.ino]
    }
}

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

/// Tries exclusive creation of a process- and sequence-specific staging entry.
pub fn retry_unique_name<T>(
    mut make_name: impl FnMut(u32, u64) -> String,
    mut try_create: impl FnMut(&str) -> io::Result<T>,
) -> io::Result<(String, T)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static UNIQUE_NAME_SEQ: AtomicU64 = AtomicU64::new(1);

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
