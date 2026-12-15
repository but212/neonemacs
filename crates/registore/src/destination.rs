//! Filesystem destination resolution and read-only comparison.

use crate::{FileId, non_empty_parent, open_ambient_dir};
use cap_std::fs::{Dir, Metadata};
use std::borrow::Cow;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

struct ResolvedSaveTarget {
    key: PathBuf,
    exists: bool,
}

/// Preserve Win32's final-component spelling when there is no existing entry to resolve.
fn missing_save_target(target: &Path) -> io::Result<ResolvedSaveTarget> {
    let (Some(parent), Some(name)) = (non_empty_parent(target), target.file_name()) else {
        return Err(io::Error::other("save target has no basename or parent"));
    };
    #[cfg(windows)]
    let normalized = {
        use std::ffi::OsString;
        use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
        use std::path::{Component, Prefix};

        if !name.as_encoded_bytes().ends_with(b".") && !name.as_encoded_bytes().ends_with(b" ")
            || matches!(target.components().next(), Some(Component::Prefix(prefix))
                if prefix.kind().is_verbatim() || matches!(prefix.kind(), Prefix::DeviceNS(_)))
        {
            None
        } else {
            let mut wide: Vec<u16> = name.encode_wide().collect();
            while matches!(wide.last(), Some(0x20 | 0x2e)) {
                wide.pop();
            }
            let normalized = OsString::from_wide(&wide);
            crate::stage::validate_basename(&normalized)?;
            Some(normalized)
        }
    };
    #[cfg(windows)]
    let name = normalized.as_deref().unwrap_or(name);
    Ok(ResolvedSaveTarget {
        key: fs::canonicalize(parent)?.join(name),
        exists: false,
    })
}

/// Compares resolved destinations without changing the path passed to the atomic writer.
fn save_target_key(target: &Path) -> io::Result<ResolvedSaveTarget> {
    match fs::canonicalize(target) {
        Ok(key) => Ok(ResolvedSaveTarget { key, exists: true }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => missing_save_target(target),
        Err(err) => Err(err),
    }
}

/// Identifies the destination of a visited path, even when a final link is dangling.
/// This is for ownership checks only; it does not authorize writing through that link.
fn visited_save_target_key(path: &Path) -> io::Result<Option<ResolvedSaveTarget>> {
    let mut target = path.to_path_buf();
    // Existing targets use the OS resolver. Bound the manual walk for dangling chains.
    const MAX_LINKS: usize = 40;
    for _ in 0..MAX_LINKS {
        match fs::canonicalize(&target) {
            Ok(key) => return Ok(Some(ResolvedSaveTarget { key, exists: true })),
            Err(error) => {
                let next = match fs::read_link(&target) {
                    Ok(link) => link,
                    Err(link_error) if error.kind() == io::ErrorKind::NotFound => {
                        if !matches!(
                            link_error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
                        ) {
                            return Err(link_error);
                        }
                        return match missing_save_target(&target) {
                            Ok(target) => Ok(Some(target)),
                            // A missing parent cannot be the open save directory.
                            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                            Err(err) => Err(err),
                        };
                    }
                    Err(_) => return Err(error),
                };
                target = if next.is_absolute() {
                    next
                } else {
                    let parent = non_empty_parent(&target).ok_or(error)?;
                    parent.join(next)
                };
            }
        }
    }
    Err(io::Error::other("too many links in visited file path"))
}

/// Reason why two paths could not be proven same or distinct.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DestinationUncertainty {
    PossibleAlias,
    SharedFileId,
}

impl std::fmt::Display for DestinationUncertainty {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PossibleAlias => {
                f.write_str("the filenames may be aliases under the directory's naming rules")
            }
            Self::SharedFileId => {
                f.write_str("the filenames share a file ID and may name the same directory entry")
            }
        }
    }
}

/// Read-only evidence about whether two paths lead to the same directory entry.
pub enum DestinationMatch {
    Same,
    Distinct,
    Unknown(DestinationUncertainty),
}

/// The resolved destination, compared without creating filesystem entries.
pub struct SaveDestination<'a> {
    target: &'a ResolvedSaveTarget,
    parent_id: FileId,
    parent_dir: &'a Dir,
}

impl SaveDestination<'_> {
    pub fn compare_path(&self, path: &Path) -> io::Result<DestinationMatch> {
        let Some(visited) = visited_save_target_key(path)? else {
            return Ok(DestinationMatch::Distinct);
        };
        let target = &self.target.key;
        let visited_key = &visited.key;
        if visited_key == target {
            return Ok(DestinationMatch::Same);
        }
        let same_parent_path = target.parent() == visited_key.parent();
        if !same_parent_path {
            let Some(parent) = non_empty_parent(visited_key) else {
                return Ok(DestinationMatch::Distinct);
            };
            // Canonical paths can still name the same directory via separate mounts.
            if FileId::of_dir(&open_ambient_dir(parent)?)? != self.parent_id {
                return Ok(DestinationMatch::Distinct);
            }
        }
        let Some((left, right)) = target.file_name().zip(visited_key.file_name()) else {
            return Err(io::Error::other("save destination has no basename"));
        };
        if left == right {
            return Ok(DestinationMatch::Same);
        }
        match (self.target.exists, visited.exists) {
            (true, true) => {
                let lookup = |name: &std::ffi::OsStr| {
                    let meta = self.parent_dir.symlink_metadata(name)?;
                    if meta.is_symlink() {
                        return Err(io::Error::other(
                            "a resolved filename became a symbolic link",
                        ));
                    }
                    Ok(FileId::from_metadata(&meta))
                };
                if lookup(left)? != lookup(right)? {
                    Ok(DestinationMatch::Distinct)
                } else {
                    // A shared file ID can also come from two hard links, not just one directory entry.
                    Ok(DestinationMatch::Unknown(
                        DestinationUncertainty::SharedFileId,
                    ))
                }
            }
            (false, _) | (_, false) if !distinct_filenames(left, right) => Ok(
                DestinationMatch::Unknown(DestinationUncertainty::PossibleAlias),
            ),
            _ => Ok(DestinationMatch::Distinct),
        }
    }
}

fn distinct_filenames(left: &std::ffi::OsStr, right: &std::ffi::OsStr) -> bool {
    let portable = |bytes: &[u8]| {
        bytes.first().is_some_and(u8::is_ascii_alphanumeric)
            && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
            && bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(b))
    };
    let left = left.as_encoded_bytes();
    let right = right.as_encoded_bytes();
    // A Windows 8.3 alias can contain a generated numeric or hashed tail.
    #[cfg(windows)]
    if left.contains(&b'~') || right.contains(&b'~') {
        return false;
    }
    if portable(left) && portable(right) {
        return !left.eq_ignore_ascii_case(right);
    }
    // An unequal ASCII alphanumeric in otherwise matching plain ASCII prefixes
    // survives case folding and normalization, regardless of a later Unicode suffix.
    for (a, b) in left.iter().zip(right) {
        if a.is_ascii_alphanumeric() && b.is_ascii_alphanumeric() {
            if !a.eq_ignore_ascii_case(b) {
                return true;
            }
        } else if a != b || !b"._-".contains(a) {
            break;
        }
    }
    false
}

/// Policy for missing parent directories during [`persist_checked`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ParentPolicy {
    /// Fail with `NotFound` if the parent directory does not exist.
    RequireExisting,
    /// Create missing parent directories (unless `path` is a symlink) and
    /// roll back newly created directories if preparation or staging fails.
    /// Does not roll back after atomic replacement succeeds.
    CreateAndRollback,
}

fn first_missing_dir(dir: &Path) -> Option<PathBuf> {
    if dir
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }

    let mut missing = None;
    let mut cur = Some(dir);
    while let Some(p) = cur.filter(|p| !p.as_os_str().is_empty()) {
        if fs::symlink_metadata(p).is_ok() {
            break;
        }
        missing = Some(p.to_path_buf());
        cur = p.parent();
    }
    missing
}

fn rollback_dirs(parent: &Path, root: &Path) {
    let mut cur = Some(parent);
    while let Some(dir) = cur {
        match fs::remove_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => break,
        }
        if dir == root {
            break;
        }
        cur = dir.parent();
    }
}

/// Resolves the write target and runs `validate` at preparation and on both sides of
/// atomic replacement. A post-replacement error does not undo the write. On success,
/// metadata is sampled from the same open parent; it can be unavailable.
pub fn persist_checked(
    path: &Path,
    parents: ParentPolicy,
    validate: impl Fn(SaveDestination<'_>) -> io::Result<()>,
    write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<Option<Metadata>> {
    let created_root = if parents == ParentPolicy::CreateAndRollback
        && !fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink())
        && let Some(parent) = path.parent().filter(|&p| !p.as_os_str().is_empty())
    {
        let root = first_missing_dir(parent);
        if let Err(err) = fs::create_dir_all(parent) {
            if let Some(root) = root.as_deref() {
                rollback_dirs(parent, root);
            }
            return Err(err);
        }
        root.map(|root| (parent, root))
    } else {
        None
    };

    let result = persist_checked_in_existing_parent(path, validate, write);
    if result.is_err()
        && let Some((parent, root)) = created_root
    {
        rollback_dirs(parent, &root);
    }
    result
}

fn persist_checked_in_existing_parent(
    path: &Path,
    validate: impl Fn(SaveDestination<'_>) -> io::Result<()>,
    write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<Option<Metadata>> {
    let target = if fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink()) {
        Cow::Owned(fs::canonicalize(path)?)
    } else {
        Cow::Borrowed(path)
    };
    let parent = non_empty_parent(&target)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "target directory is missing"))?;
    let directory = open_ambient_dir(parent)?;
    let resolved = save_target_key(&target)?;
    let resolved_parent = non_empty_parent(&resolved.key)
        .ok_or_else(|| io::Error::other("save destination has no parent"))?;
    let parent_id = FileId::of_dir(&directory)?;
    let check_visited_parent = |dir_path: &Path| -> io::Result<()> {
        if FileId::of_dir(&open_ambient_dir(dir_path)?)? != parent_id {
            return Err(io::Error::other("save directory changed"));
        }
        Ok(())
    };
    check_visited_parent(resolved_parent)?;
    validate(SaveDestination {
        target: &resolved,
        parent_id,
        parent_dir: &directory,
    })?;
    let name = resolved
        .key
        .file_name()
        .ok_or_else(|| io::Error::other("save destination has no basename"))?;
    let permissions = fs::metadata(&resolved.key)
        .ok()
        .map(|meta| meta.permissions());
    let check = || {
        check_visited_parent(parent)?;
        let current = save_target_key(path)
            .ok()
            .filter(|current| current.key == resolved.key)
            .ok_or_else(|| io::Error::other("save destination changed"))?;
        validate(SaveDestination {
            target: &current,
            parent_id,
            parent_dir: &directory,
        })
    };
    crate::persist(&directory, name, permissions, Some(&check), write)?;
    Ok(directory.metadata(name).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::open_ambient_dir;

    fn open_parent(path: &Path) -> (cap_std::fs::Dir, FileId) {
        let dir = open_ambient_dir(path).unwrap();
        let id = FileId::of_dir(&dir).unwrap();
        (dir, id)
    }

    fn compare_in(
        parent_dir: &cap_std::fs::Dir,
        parent_id: FileId,
        target: &ResolvedSaveTarget,
        visited: &Path,
    ) -> io::Result<DestinationMatch> {
        SaveDestination {
            target,
            parent_id,
            parent_dir,
        }
        .compare_path(visited)
    }

    #[test]
    fn ownership_uses_the_same_directory_even_with_a_different_parent_spelling() {
        let dir = tempfile::tempdir().unwrap();
        // Model a resolver that retains two spellings for the same directory,
        // as on Linux bind mounts, without requiring a mount in this test.
        let parent = fs::canonicalize(dir.path()).unwrap();
        let child = parent.join("child");
        fs::create_dir(&child).unwrap();
        let visited = parent.join("note.txt");
        let alias = dir.path().join("child").join("..").join("note.txt");
        assert_ne!(alias.parent(), visited.parent());
        let (directory, parent_id) = open_parent(alias.parent().unwrap());
        let missing = ResolvedSaveTarget {
            key: alias.clone(),
            exists: false,
        };
        assert!(matches!(
            compare_in(&directory, parent_id, &missing, &visited),
            Ok(DestinationMatch::Same)
        ));
        assert!(matches!(
            compare_in(&directory, parent_id, &missing, &parent.join("Note.txt")),
            Ok(DestinationMatch::Unknown(
                DestinationUncertainty::PossibleAlias
            ))
        ));
        fs::write(&visited, b"keep").unwrap();
        let existing = ResolvedSaveTarget {
            key: alias,
            exists: true,
        };
        assert!(matches!(
            compare_in(&directory, parent_id, &existing, &visited),
            Ok(DestinationMatch::Same)
        ));
    }

    #[test]
    fn existing_names_with_the_same_file_id_are_not_proven_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("note.txt");
        let alias = dir.path().join("alias.txt");
        let other = dir.path().join("other.txt");
        fs::write(&target, b"keep").unwrap();
        fs::hard_link(&target, &alias).unwrap();
        fs::write(&other, b"independent").unwrap();
        assert_ne!(
            fs::canonicalize(&target).unwrap(),
            fs::canonicalize(&alias).unwrap()
        );

        let validate = |destination: SaveDestination<'_>| {
            assert!(matches!(
                destination.compare_path(&other),
                Ok(DestinationMatch::Distinct)
            ));
            match destination.compare_path(&alias)? {
                DestinationMatch::Unknown(reason) => Err(io::Error::other(reason.to_string())),
                DestinationMatch::Distinct => Ok(()),
                DestinationMatch::Same => {
                    panic!("a shared file ID does not prove the names are aliases")
                }
            }
        };
        let result = persist_checked(
            &target,
            ParentPolicy::RequireExisting,
            validate,
            |w| w.write_all(b"new"),
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        assert_eq!(fs::read(&alias).unwrap(), b"keep");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn missing_ownership_uses_only_read_only_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("other");
        fs::create_dir(&other).unwrap();
        let target = save_target_key(&dir.path().join("café.txt")).unwrap();
        let (directory, parent_id) = open_parent(dir.path());
        for (relative, is_same) in [
            ("café.txt", true),
            ("new.txt", false),
            ("other/café.txt", false),
            ("gone/café.txt", false),
        ] {
            let comparison =
                compare_in(&directory, parent_id, &target, &dir.path().join(relative)).unwrap();
            assert!(
                matches!(
                    (comparison, is_same),
                    (DestinationMatch::Same, true) | (DestinationMatch::Distinct, false)
                ),
                "{relative}"
            );
        }
        assert!(matches!(
            compare_in(
                &directory,
                parent_id,
                &target,
                &dir.path().join("cafe\u{301}.txt")
            ),
            Ok(DestinationMatch::Unknown(
                DestinationUncertainty::PossibleAlias
            ))
        ));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        assert_eq!(fs::read_dir(other).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn unresolvable_visited_link_is_not_treated_as_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("loop.txt");
        std::os::unix::fs::symlink("loop.txt", &link).unwrap();
        let target = save_target_key(&dir.path().join("new.txt")).unwrap();
        let directory = open_ambient_dir(dir.path()).unwrap();
        assert!(
            SaveDestination {
                target: &target,
                parent_id: FileId::of_dir(&directory).unwrap(),
                parent_dir: &directory,
            }
            .compare_path(&link)
            .is_err()
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn save_rejects_a_final_symlink_retargeted_after_validation() {
        #[cfg(unix)]
        use std::os::unix::fs::symlink as symlink_file;
        #[cfg(windows)]
        use std::os::windows::fs::symlink_file;

        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original.txt");
        let other = dir.path().join("other.txt");
        let link = dir.path().join("link.txt");
        fs::write(&original, b"validated").unwrap();
        fs::write(&other, b"keep").unwrap();
        #[cfg(windows)]
        if let Err(error) = symlink_file(&original, &link) {
            // Windows requires Developer Mode or the symlink privilege.
            assert_eq!(error.raw_os_error(), Some(1314));
            return;
        }
        #[cfg(unix)]
        symlink_file(&original, &link).unwrap();
        let replacement = dir.path().join("replacement.txt");
        symlink_file(&other, &replacement).unwrap();
        let validate = |key: SaveDestination<'_>| {
            assert_eq!(key.target.key, fs::canonicalize(&original).unwrap());
            fs::rename(&replacement, &link).unwrap();
            Ok(())
        };
        let result = persist_checked(
            &link,
            ParentPolicy::RequireExisting,
            validate,
            |w| w.write_all(b"replace"),
        );
        assert_eq!(fs::read(&link).unwrap(), b"keep");
        assert_eq!(fs::read(&original).unwrap(), b"validated");
        assert_eq!(result.unwrap_err().to_string(), "save destination changed");
    }

    #[cfg(any(unix, windows))]
    fn link_dir(path: &Path, target: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, path).unwrap();
        #[cfg(windows)]
        {
            let output = std::process::Command::new("powershell.exe")
                    .args(["-NoProfile", "-NonInteractive", "-Command",
                        "New-Item -ItemType Junction -Path $env:TEST_LINK -Target $env:TEST_TARGET -ErrorAction Stop"])
                    .env("TEST_LINK", path)
                    .env("TEST_TARGET", target)
                    .output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn save_checks_visited_aliases_on_both_sides_of_rename() {
        for (retarget_after_check, expected_contents) in [(0, &b"keep"[..]), (1, &b"replace"[..])] {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("source");
            let destination = dir.path().join("destination");
            let link = dir.path().join("link");
            fs::create_dir(&source).unwrap();
            fs::create_dir(&destination).unwrap();
            let target = destination.join("note.txt");
            let visited = link.join("note.txt");
            fs::write(source.join("note.txt"), b"source").unwrap();
            fs::write(&target, b"keep").unwrap();
            link_dir(&link, &source);

            let checks = std::cell::Cell::new(0);
            let validate = |key: SaveDestination<'_>| {
                match key.compare_path(&visited)? {
                    DestinationMatch::Same => {
                        return Err(io::Error::other("destination is visited"));
                    }
                    DestinationMatch::Unknown(reason) => {
                        return Err(io::Error::other(reason.to_string()));
                    }
                    DestinationMatch::Distinct => {}
                }
                if checks.get() == retarget_after_check {
                    fs::rename(&link, dir.path().join("old-link")).unwrap();
                    link_dir(&link, &destination);
                }
                checks.set(checks.get() + 1);
                Ok(())
            };
            let result = persist_checked(
                &target,
                ParentPolicy::RequireExisting,
                validate,
                |w| w.write_all(b"replace"),
            );
            assert_eq!(result.unwrap_err().to_string(), "destination is visited");
            assert_eq!(fs::read(&target).unwrap(), expected_contents);
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn save_does_not_overwrite_a_replacement_parent_after_validation() {
        let dir = tempfile::tempdir().unwrap();
        let visited = dir.path().join("visited");
        let original = dir.path().join("original");
        let other = dir.path().join("other");
        let target = visited.join("note.txt");
        fs::create_dir(&original).unwrap();
        fs::create_dir(&other).unwrap();
        fs::write(original.join("note.txt"), b"validated").unwrap();
        fs::write(other.join("note.txt"), b"keep").unwrap();
        link_dir(&visited, &original);
        let key = save_target_key(&target).unwrap();

        let validate = |actual_key: SaveDestination<'_>| {
            assert_eq!(actual_key.target.key, key.key);
            fs::rename(&visited, dir.path().join("moved-link")).unwrap();
            link_dir(&visited, &other);
            Ok(())
        };
        let result = persist_checked(
            &target,
            ParentPolicy::RequireExisting,
            validate,
            |w| w.write_all(b"replace"),
        );
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        assert_eq!(fs::read(original.join("note.txt")).unwrap(), b"validated");
        assert_eq!(result.unwrap_err().to_string(), "save directory changed");
    }

    #[test]
    fn root_visited_path_is_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let target = save_target_key(&dir.path().join("note.txt")).unwrap();
        let (directory, parent_id) = open_parent(dir.path());
        assert!(matches!(
            compare_in(&directory, parent_id, &target, Path::new("/")),
            Ok(DestinationMatch::Distinct)
        ));
    }

    #[test]
    fn first_missing_dir_ignores_parent_dir_segments() {
        let dir = tempfile::tempdir().unwrap();
        let unnormalized = dir.path().join("a/../b");
        assert_eq!(first_missing_dir(&unnormalized), None);
    }

    #[test]
    fn rollback_dirs_cleans_partial_prefix_when_leaf_was_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("existing");
        fs::create_dir(&existing).unwrap();
        let sentinel = existing.join("keep.txt");
        fs::write(&sentinel, b"keep").unwrap();

        let root = existing.join("a");
        fs::create_dir(&root).unwrap();
        let parent = root.join("b");
        rollback_dirs(&parent, &root);

        assert!(!root.exists());
        assert_eq!(fs::read(&sentinel).unwrap(), b"keep");
    }

    #[test]
    fn missing_vs_existing_possible_alias_is_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let (directory, parent_id) = open_parent(dir.path());

        let target_missing = save_target_key(&dir.path().join("note.txt")).unwrap();
        fs::write(dir.path().join("Note.txt"), b"visited").unwrap();
        assert!(matches!(
            compare_in(
                &directory,
                parent_id,
                &target_missing,
                &dir.path().join("Note.txt")
            ),
            Ok(DestinationMatch::Unknown(
                DestinationUncertainty::PossibleAlias
            ))
        ));

        let target_existing = save_target_key(&dir.path().join("Note.txt")).unwrap();
        fs::remove_file(dir.path().join("Note.txt")).unwrap();
        assert!(matches!(
            compare_in(
                &directory,
                parent_id,
                &target_existing,
                &dir.path().join("note.txt")
            ),
            Ok(DestinationMatch::Unknown(
                DestinationUncertainty::PossibleAlias
            ))
        ));
    }
}
