//! Filesystem destination resolution and read-only comparison.

use crate::{check_visited_parent, dir_id, meta_id, non_empty_parent, path_dir_id, persist_with};
use cap_std::fs::{Dir, Metadata};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Follows a final symlink once, leaving parent traversal to the atomic writer.
fn resolve_save_target(path: &Path) -> io::Result<PathBuf> {
    if fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink()) {
        fs::canonicalize(path)
    } else {
        Ok(path.to_path_buf())
    }
}

enum ResolvedSaveTarget {
    Existing(PathBuf),
    Missing(PathBuf),
}

impl ResolvedSaveTarget {
    fn key(&self) -> &Path {
        match self {
            Self::Existing(key) | Self::Missing(key) => key,
        }
    }
}

fn missing_save_target(target: &Path) -> io::Result<ResolvedSaveTarget> {
    let (Some(parent), Some(name)) = (non_empty_parent(target), target.file_name()) else {
        return Err(io::Error::other("save target has no basename or parent"));
    };
    #[cfg(windows)]
    let name = crate::windows::missing_basename(target, name)?;
    Ok(ResolvedSaveTarget::Missing(
        fs::canonicalize(parent)?.join(name),
    ))
}

/// Compares resolved destinations without changing the path passed to the atomic writer.
fn save_target_key(target: &Path) -> io::Result<ResolvedSaveTarget> {
    match fs::canonicalize(target) {
        Ok(key) => Ok(ResolvedSaveTarget::Existing(key)),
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
            Ok(key) => return Ok(Some(ResolvedSaveTarget::Existing(key))),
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

/// Read-only evidence about whether two paths lead to the same directory entry.
pub enum DestinationMatch {
    Same,
    Distinct,
    Unknown(io::Error),
}

/// The resolved destination, compared without creating filesystem entries.
pub struct SaveDestination<'a>(&'a ResolvedSaveTarget, [u64; 2], &'a Dir);

impl SaveDestination<'_> {
    pub fn compare_path(&self, path: &Path) -> DestinationMatch {
        let visited = match visited_save_target_key(path) {
            Ok(Some(visited)) => visited,
            Ok(None) => return DestinationMatch::Distinct,
            Err(error) => return DestinationMatch::Unknown(error),
        };
        let target = self.0.key();
        let visited_key = visited.key();
        if visited_key == target {
            return DestinationMatch::Same;
        }
        let same_parent_path = target.parent() == visited_key.parent();
        if !same_parent_path {
            let Some(parent) = non_empty_parent(visited_key) else {
                return DestinationMatch::Unknown(io::Error::other("visited target has no parent"));
            };
            // Canonical paths can still name the same directory via separate mounts.
            match path_dir_id(parent) {
                Ok(id) if id != self.1 => return DestinationMatch::Distinct,
                Ok(_) => {}
                Err(error) => return DestinationMatch::Unknown(error),
            }
        }
        let Some((left, right)) = target.file_name().zip(visited_key.file_name()) else {
            return DestinationMatch::Unknown(io::Error::other("target has no basename"));
        };
        if left == right {
            return DestinationMatch::Same;
        }
        match (self.0, &visited) {
            (ResolvedSaveTarget::Existing(_), ResolvedSaveTarget::Existing(_)) => {
                compare_existing_names(self.2, left, right)
            }
            (ResolvedSaveTarget::Missing(_), ResolvedSaveTarget::Missing(_))
                if !distinct_filenames(left, right) =>
            {
                DestinationMatch::Unknown(io::Error::other(
                    "the filenames may be aliases under the directory's naming rules",
                ))
            }
            _ => DestinationMatch::Distinct,
        }
    }
}

fn compare_existing_names(
    dir: &Dir,
    left: &std::ffi::OsStr,
    right: &std::ffi::OsStr,
) -> DestinationMatch {
    let lookup = |name: &std::ffi::OsStr| {
        let meta = dir.symlink_metadata(name)?;
        if meta.is_symlink() {
            return Err(io::Error::other(
                "a resolved filename became a symbolic link",
            ));
        }
        Ok(meta_id(&meta))
    };
    match (lookup(left), lookup(right)) {
        (Ok(left), Ok(right)) if left != right => DestinationMatch::Distinct,
        // A shared file ID can also come from two hard links, not just one directory entry.
        (Ok(_), Ok(_)) => DestinationMatch::Unknown(io::Error::other(
            "the filenames share a file ID and may name the same directory entry",
        )),
        (Err(error), _) | (_, Err(error)) => DestinationMatch::Unknown(error),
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

/// Resolves the write target and runs `validate` at preparation and on both sides of
/// atomic replacement. A post-replacement error does not undo the write. On success,
/// metadata is sampled from the same open parent; it can be unavailable.
pub fn persist_checked(
    path: &Path,
    validate: impl Fn(SaveDestination<'_>) -> io::Result<()>,
    write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<Option<Metadata>> {
    let target = resolve_save_target(path)?;
    let prepare = |directory: &Dir| {
        let resolved = save_target_key(&target)?;
        let parent = non_empty_parent(resolved.key())
            .ok_or_else(|| io::Error::other("save destination has no parent"))?;
        let parent_id = dir_id(directory)?;
        check_visited_parent(parent, parent_id)?;
        validate(SaveDestination(&resolved, parent_id, directory))?;
        let permissions = fs::metadata(resolved.key())
            .ok()
            .map(|meta| meta.permissions());
        // The native Windows rename does not apply Win32 filename normalization.
        #[cfg(windows)]
        let replacement_name = Some(
            resolved
                .key()
                .file_name()
                .ok_or_else(|| io::Error::other("save destination has no basename"))?
                .to_os_string(),
        );
        #[cfg(not(windows))]
        let replacement_name = None;
        Ok((permissions, replacement_name, move |directory: &Dir| {
            let current = save_target_key(path)
                .ok()
                .filter(|current| current.key() == resolved.key())
                .ok_or_else(|| io::Error::other("save destination changed"))?;
            validate(SaveDestination(&current, parent_id, directory))
        }))
    };
    persist_with(&target, prepare, write)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::open_ambient_dir;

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
        let directory = open_ambient_dir(alias.parent().unwrap()).unwrap();
        let parent_id = dir_id(&directory).unwrap();
        let missing = ResolvedSaveTarget::Missing(alias.clone());
        let destination = SaveDestination(&missing, parent_id, &directory);
        assert!(matches!(
            destination.compare_path(&visited),
            DestinationMatch::Same
        ));
        assert!(matches!(
            destination.compare_path(&parent.join("Note.txt")),
            DestinationMatch::Unknown(_)
        ));
        fs::write(&visited, b"keep").unwrap();
        let existing = ResolvedSaveTarget::Existing(alias);
        assert!(matches!(
            SaveDestination(&existing, parent_id, &directory).compare_path(&visited),
            DestinationMatch::Same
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
                DestinationMatch::Distinct
            ));
            match destination.compare_path(&alias) {
                DestinationMatch::Unknown(error) => Err(error),
                DestinationMatch::Distinct => Ok(()),
                DestinationMatch::Same => {
                    panic!("a shared file ID does not prove the names are aliases")
                }
            }
        };
        let result = persist_checked(&target, validate, |w| w.write_all(b"new"));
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
        let directory = open_ambient_dir(dir.path()).unwrap();
        let destination = SaveDestination(&target, dir_id(&directory).unwrap(), &directory);
        for (relative, is_same) in [
            ("café.txt", true),
            ("new.txt", false),
            ("other/café.txt", false),
            ("gone/café.txt", false),
        ] {
            let comparison = destination.compare_path(&dir.path().join(relative));
            assert!(
                matches!(
                    (comparison, is_same),
                    (DestinationMatch::Same, true) | (DestinationMatch::Distinct, false)
                ),
                "{relative}"
            );
        }
        assert!(matches!(
            destination.compare_path(&dir.path().join("cafe\u{301}.txt")),
            DestinationMatch::Unknown(_)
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
        assert!(matches!(
            SaveDestination(&target, dir_id(&directory).unwrap(), &directory).compare_path(&link),
            DestinationMatch::Unknown(_)
        ));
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
            assert_eq!(key.0.key(), fs::canonicalize(&original).unwrap());
            fs::rename(&replacement, &link).unwrap();
            Ok(())
        };
        let result = persist_checked(&link, validate, |w| w.write_all(b"replace"));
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
                match key.compare_path(&visited) {
                    DestinationMatch::Same => {
                        return Err(io::Error::other("destination is visited"));
                    }
                    DestinationMatch::Unknown(error) => return Err(error),
                    DestinationMatch::Distinct => {}
                }
                if checks.get() == retarget_after_check {
                    fs::rename(&link, dir.path().join("old-link")).unwrap();
                    link_dir(&link, &destination);
                }
                checks.set(checks.get() + 1);
                Ok(())
            };
            let result = persist_checked(&target, validate, |w| w.write_all(b"replace"));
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
            assert_eq!(actual_key.0.key(), key.key());
            fs::rename(&visited, dir.path().join("moved-link")).unwrap();
            link_dir(&visited, &other);
            Ok(())
        };
        let result = persist_checked(&target, validate, |w| w.write_all(b"replace"));
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        assert_eq!(fs::read(original.join("note.txt")).unwrap(), b"validated");
        assert_eq!(result.unwrap_err().to_string(), "save directory changed");
    }
}
