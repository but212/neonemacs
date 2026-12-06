//! What the core asks the shell to do (`Effect`) and what the shell reports back (`Event`).
//!
//! The core performs no I/O. Each `Effect` is answered by at most one `Event` (I-15).
//! An interactive session handles `RunShell`, `ReloadInit`, and `Suspend` itself.

use crate::Doc;
use crate::buffer::{BufferId, BufferRevision};
use crate::config::ShellSpec;
use crate::eol::Eol;
use crate::file::{DiskCheckpoint, FilePath, ReadOutcome};
use crate::keymap::Key;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::{any::Any, marker::PhantomData};

pub type Effects = Vec<Effect>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Reads the disk state of `path` (I-04).
    StatDisk {
        target: StatTarget,
        path: FilePath,
    },
    /// Writes a buffer atomically after the I-04 check or a confirmation. The host must
    /// return exactly one [`Event::Written`], including when it skips the write.
    WriteFile(WriteRequest),
    /// Reads `path`. A file longer than `max_size` produces `ReadOutcome::TooLarge` without reading its body.
    ReadFile {
        target: ReadTarget,
        path: FilePath,
        max_size: u64,
    },
    /// Probes for an orphan `.rec` crash recovery file matching `path` for buffer `id`.
    ProbeRecovery {
        id: BufferId,
        path: FilePath,
    },
    /// Removes `.rec` crash recovery files after user confirmation or explicit decline.
    DeleteRecovery(RecoveryCleanup),
    RunShell {
        command: String,
        shell: ShellSpec,
    },
    RunLua {
        name: String,
    },
    /// Reads `init.lua` again and replaces the settings and the Lua state with the result (I-58).
    ReloadInit,
    /// Suspends the interactive terminal session (`SIGTSTP` on Unix).
    Suspend,
}

/// The source binding and destination of a validated write. The host returns this request
/// unchanged in [`Event::Written`]. Each attempt has a distinct identity, even if its paths
/// are unchanged. An own-file save has the same source and destination.
///
/// ```compile_fail,E0616
/// use neonemacs_core::{FilePath, effect::WriteRequest};
/// fn retarget(mut request: WriteRequest, path: FilePath) {
///     request.path = path;
/// }
/// ```
#[derive(Debug, Clone)]
pub struct WriteRequest {
    id: BufferId,
    source_path: Option<FilePath>,
    path: FilePath,
    attempt: Arc<()>,
}

impl PartialEq for WriteRequest {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.attempt, &other.attempt)
    }
}

impl Eq for WriteRequest {}

impl WriteRequest {
    #[must_use]
    pub const fn id(&self) -> BufferId {
        self.id
    }

    #[must_use]
    pub const fn source_path(&self) -> Option<&FilePath> {
        self.source_path.as_ref()
    }

    #[must_use]
    pub const fn path(&self) -> &FilePath {
        &self.path
    }

    #[must_use]
    pub(crate) fn new(id: BufferId, source_path: Option<FilePath>, path: FilePath) -> Self {
        Self {
            id,
            source_path,
            path,
            attempt: Arc::new(()),
        }
    }

    #[must_use]
    pub(crate) fn save(id: BufferId, path: FilePath) -> Self {
        Self::new(id, Some(path.clone()), path)
    }
}

/// Why a disk state was read (I-04).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatTarget {
    /// Save buffer `id` to its own file. A change since the read asks first.
    Save(BufferId),
    /// Write buffer `id` to the stat path (`write-file`). An existing file asks first.
    SaveAs(BufferId),
}

impl StatTarget {
    #[must_use]
    pub const fn id(self) -> BufferId {
        match self {
            Self::Save(id) | Self::SaveAs(id) => id,
        }
    }
}

/// Result of inspecting a save destination, not a stored buffer checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatOutcome {
    Missing,
    Present(DiskCheckpoint),
    Failed(String),
}

/// Why a file was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadTarget {
    /// A new buffer for the file. `show` selects it in the window.
    Open { line: Option<usize>, show: bool },
    /// Reload the buffer `id` from its file.
    Revert(BufferId),
}

/// How `init.lua` was applied. The settings never hold part of it (I-54).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitLoad {
    /// There is no `init.lua`. The settings are the bundled ones.
    Absent,
    /// The settings are the bundled ones plus all of `init.lua`.
    Applied,
    /// `init.lua` was not applied. The text says why: the read error or the whole Lua error.
    Rejected(String),
}

/// Shell-issued cleanup token. The core only passes it back on a `y` or `n` answer.
/// Clones share the same token identity; separately issued tokens never compare equal.
///
/// ```compile_fail,E0609
/// use neonemacs_core::effect::RecoveryCleanup;
/// fn inspect(token: &RecoveryCleanup) -> usize {
///     token.snapshots.len()
/// }
/// ```
///
/// ```compile_fail,E0308
/// use neonemacs_core::effect::RecoveryCleanup;
/// struct HostAction;
/// impl Drop for HostAction {
///     fn drop(&mut self) { panic!("host code ran"); }
/// }
/// let _token = RecoveryCleanup::new::<HostAction>(HostAction);
/// ```
#[derive(Debug, Clone)]
pub struct RecoveryCleanup(Arc<dyn Any + Send + Sync>);

// Type erasure hides the issuer tag. No value of that type is stored or dropped.
struct CleanupFrames<Issuer>(Vec<Vec<u8>>, PhantomData<fn() -> Issuer>);

impl RecoveryCleanup {
    /// Carries inert bytes tagged with an issuer-chosen type. Use a private tag
    /// so callers cannot construct tokens accepted by the issuer.
    #[must_use]
    pub fn new<Issuer: 'static>(frames: Vec<Vec<u8>>) -> Self {
        Self(Arc::new(CleanupFrames::<Issuer>(frames, PhantomData)))
    }

    /// Returns the byte frames only to a caller with the matching issuer tag.
    #[must_use]
    pub fn frames<Issuer: 'static>(&self) -> Option<&[Vec<u8>]> {
        self.0
            .downcast_ref::<CleanupFrames<Issuer>>()
            .map(|frames| frames.0.as_slice())
    }
}

impl PartialEq for RecoveryCleanup {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for RecoveryCleanup {}

/// Decoded crash recovery snapshot returned by `Event::RecoveryProbed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredFile {
    pub doc: Doc,
    pub eol: Eol,
    pub cleanup: RecoveryCleanup,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Key(Key),
    /// Run a command by name. The Lua `run` function sends this.
    Run(String),
    Disk {
        target: StatTarget,
        path: FilePath,
        outcome: StatOutcome,
    },
    /// Releases the pending write. A success reports a [`DiskCheckpoint`] and the written revision.
    /// If replacement succeeded but metadata is unavailable, return an error that says so.
    ///
    /// ```compile_fail,E0308
    /// use neonemacs_core::{BufferRevision, DiskState};
    /// use neonemacs_core::effect::{Event, WriteRequest};
    ///
    /// fn missing_checkpoint(request: WriteRequest, revision: BufferRevision) -> Event {
    ///     Event::Written { request, result: Ok((DiskState::Unknown, revision)) }
    /// }
    /// ```
    Written {
        request: WriteRequest,
        result: Result<(DiskCheckpoint, BufferRevision), String>,
    },
    FileRead {
        target: ReadTarget,
        path: FilePath,
        result: Result<ReadOutcome, String>,
    },
    RecoveryProbed {
        id: BufferId,
        result: Result<Option<RecoveredFile>, String>,
    },
    /// Reports a cleanup failure; successful cleanup does not change the editor.
    RecoveryCleanupFailed(String),
    /// Raw stdout and stderr of a shell command, or the reason it did not start.
    ShellDone(Result<String, String>),
    /// Error text when the Lua command failed. The core shows its first line.
    LuaDone(Result<(), String>),
    /// Reports the session's `ReloadInit` outcome for messages and logging. The session
    /// commits successful settings and the Lua state before sending this event.
    InitLoaded(InitLoad),
}
