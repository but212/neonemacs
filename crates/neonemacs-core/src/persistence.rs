//! Host persistence, file-load, save-check, and recovery protocol (§3.1, §3.2, I-03, I-04, I-23).
//! Bridges `Effect::{StatDisk, WriteFile, ReadFile, ProbeRecovery, DeleteRecovery}` and
//! `Event::{Disk, FileRead, RecoveryProbed}` independently of user command dispatch.

use crate::buffer::{Buffer, BufferId};
use crate::editor::{Confirm, Editor};
use crate::effect::{Effect, ReadTarget, RecoveredFile, StatOutcome, StatTarget, WriteRequest};
use crate::file::{Backing, DiskState, FilePath, ReadOutcome};
use crate::{Doc, goto_line_offset};
use alloc::format;
use alloc::string::String;
use core::num::NonZeroUsize;

/// Reuses an existing buffer or asks the shell to read a resolved `path` for a new one.
/// `line` sets the starting point only for a new buffer; `show` selects either buffer.
#[must_use]
pub fn request_open(
    ed: Editor,
    path: FilePath,
    line: Option<NonZeroUsize>,
    show: bool,
) -> (Editor, Option<Effect>) {
    if let Some(id) = ed.buffers().find_by_path(path.as_str()).map(Buffer::id) {
        return (if show { ed.switch_to(id) } else { ed }, None);
    }
    let effect = Effect::ReadFile {
        target: ReadTarget::Open { line, show },
        path,
        max_size: ed.config().max_file_size(),
    };
    (ed, Some(effect))
}

/// Asks the shell to read the file again. The result comes back as `FileRead`.
pub fn revert_now(ed: Editor, id: BufferId) -> (Editor, Option<Effect>) {
    let Some(buffer) = ed.buffers().find_by_id(id) else {
        return (ed, None);
    };
    let Some(path) = buffer.backing().resolved_path().cloned() else {
        return (ed.set_message("Buffer has no file to revert to"), None);
    };
    let effect = Effect::ReadFile {
        target: ReadTarget::Revert(id),
        path,
        max_size: ed.config().max_file_size(),
    };
    (ed, Some(effect))
}

/// Applies the result of a file read: a new buffer for `Open`, a reload for `Revert`.
/// A file over `max-file-size` is refused: `Open` makes no buffer, `Revert` keeps the buffer
/// unchanged (I-03). Only a new buffer triggers a recovery probe.
pub fn file_read(
    ed: Editor,
    target: ReadTarget,
    path: FilePath,
    result: Result<ReadOutcome, String>,
) -> (Editor, Option<Effect>) {
    if let ReadTarget::Revert(id) = target {
        let Some(buffer) = ed.buffers().find_by_id(id) else {
            return (ed, None);
        };
        if buffer.backing().resolved_path() != Some(&path) {
            return (
                ed.set_message("Revert failed: buffer no longer visits that file"),
                None,
            );
        }
    }
    let default_eol = ed.config().default_eol();
    if let ReadTarget::Open { show, .. } = target
        && let Some(id) = ed.buffers().find_by_path(path.as_str()).map(Buffer::id)
    {
        // A read response can arrive after another open of the same path (I-23).
        return (if show { ed.switch_to(id) } else { ed }, None);
    }
    let (doc, disk, eol) = match result {
        Ok(ReadOutcome::Loaded {
            doc,
            checkpoint,
            eol,
        }) => (
            doc,
            checkpoint.map_or(DiskState::Unknown, DiskState::Known),
            eol.unwrap_or(default_eol),
        ),
        Ok(ReadOutcome::Missing) if matches!(target, ReadTarget::Open { .. }) => {
            (Doc::default(), DiskState::Missing, default_eol)
        }
        Ok(ReadOutcome::Missing) => {
            let ed = ed.set_message(format!("Revert failed: {} does not exist", path.as_str()));
            return (ed, None);
        }
        Ok(ReadOutcome::TooLarge { len, max_size }) => {
            let ed = ed.set_message(format!(
                "File too large: {len} bytes (max-file-size {max_size})"
            ));
            return (ed, None);
        }
        Err(e) => {
            let message = match target {
                ReadTarget::Open { .. } => format!("Cannot open {}: {e}", path.as_str()),
                ReadTarget::Revert(_) => format!("Revert failed: {e}"),
            };
            return (ed.set_message(message), None);
        }
    };
    match target {
        ReadTarget::Open { line, show } => {
            let (mut ed, id) = ed.add_buffer_with_eol(
                path.buffer_name(),
                doc,
                Backing::File {
                    path: path.clone(),
                    disk,
                },
                eol,
            );
            if let Some(n) = line {
                let pos = goto_line_offset(ed.buffer_by_id(id).text(), n.get());
                ed = ed.with_buffer(id, |b| b.set_saved_point(pos));
            }
            if show {
                ed = ed.switch_to(id);
            }
            (ed, Some(Effect::ProbeRecovery { id, path }))
        }
        ReadTarget::Revert(id) => {
            let ed = ed
                .replace_buffer_text(id, |b| {
                    b.replace_from_disk(doc, Backing::File { path, disk }, eol)
                })
                .set_message("Reverted");
            (ed, None)
        }
    }
}

/// Prompts for a crash backup or reports why it could not be read.
#[must_use]
pub fn recovery_probed(
    ed: Editor,
    id: BufferId,
    result: Result<Option<RecoveredFile>, String>,
) -> Editor {
    let Some(buffer) = ed.buffers().iter().find(|b| b.id() == id) else {
        return ed;
    };
    let name = buffer.name();
    match result {
        Ok(Some(rec)) => {
            let prompt = format!("Recover {name} from crash backup? (y or n)");
            ed.enqueue_recovery(id, rec, prompt)
        }
        Ok(None) => ed,
        Err(error) => {
            let notice = format!("Cannot recover {name}: {error}");
            ed.append_message(notice)
        }
    }
}

/// Another buffer may claim the destination while a stat or confirmation is pending (I-23).
pub(crate) fn destination_conflict(ed: &Editor, id: BufferId, path: &FilePath) -> Option<String> {
    let other = ed
        .buffers()
        .find_by_path(path.as_str())
        .filter(|b| b.id() != id)?;
    Some(format!(
        "Buffer {} is visiting {}",
        other.name(),
        path.as_str()
    ))
}

/// Applies the inspection of a save destination (I-03).
///
/// An own-file save asks unless the inspection matches the recorded checkpoint or absence.
/// A save-as to another path asks if that file exists. A failed inspection never writes.
/// A regular save is canceled if the buffer no longer visits the checked path.
#[must_use]
pub(crate) fn disk_inspected(
    ed: Editor,
    target: StatTarget,
    path: FilePath,
    outcome: StatOutcome,
) -> (Editor, Option<Effect>) {
    let id = target.id();
    let Some(buffer) = ed.buffers().find_by_id(id) else {
        return (ed, None);
    };
    let inspected = match outcome {
        StatOutcome::Missing => DiskState::Missing,
        StatOutcome::Present(checkpoint) => DiskState::Known(checkpoint),
        StatOutcome::Failed(error) => {
            return (
                ed.set_message(format!(
                    "Cannot check {} before saving: {error}",
                    path.as_str()
                )),
                None,
            );
        }
    };
    let source = buffer.backing().resolved_path();
    let own = source == Some(&path);
    if matches!(target, StatTarget::SaveAs(_)) && !own {
        if let Some(message) = destination_conflict(&ed, id, &path) {
            return (ed.set_message(message), None);
        }
        if matches!(inspected, DiskState::Known(_)) {
            let message = format!("File {} exists; overwrite? (y or n)", path.as_str());
            let ed = ed.confirm(Confirm::OverwriteFile { id, path }, message);
            return (ed, None);
        }
        let request = WriteRequest::new(id, source.cloned(), path);
        return ed.begin_write(request);
    }
    if !own {
        return (
            ed.set_message("Save canceled: buffer now visits a different file"),
            None,
        );
    }
    if buffer.backing().disk() == inspected {
        ed.begin_write(WriteRequest::save(id, path))
    } else {
        let ed = ed.confirm(
            Confirm::SaveExternal { id, path },
            "File changed on disk since it was read; overwrite? (y or n)",
        );
        (ed, None)
    }
}

/// Runs the action that a yes answer to `question` allows.
#[must_use]
pub fn confirmed(ed: Editor, question: Confirm) -> (Editor, Option<Effect>) {
    match question {
        Confirm::SaveExternal { id, path } => {
            let Some(buffer) = ed.buffers().find_by_id(id) else {
                return (ed, None);
            };
            if buffer.backing().resolved_path() != Some(&path) {
                return (
                    ed.set_message("Save canceled: buffer now visits a different file"),
                    None,
                );
            }
            ed.begin_write(WriteRequest::save(id, path))
        }
        Confirm::OverwriteFile { id, path } => {
            let Some(buffer) = ed.buffers().find_by_id(id) else {
                return (ed, None);
            };
            if let Some(message) = destination_conflict(&ed, id, &path) {
                return (ed.set_message(message), None);
            }
            let request = WriteRequest::new(id, buffer.backing().resolved_path().cloned(), path);
            ed.begin_write(request)
        }
        Confirm::QuitUnsaved => (ed.set_quit(true), None),
        Confirm::KillModified(id) => {
            let ed = if ed.buffers().find_by_id(id).is_some() {
                ed.kill_buffer_id(id)
            } else {
                ed
            };
            (ed, None)
        }
        Confirm::RevertModified(id) => revert_now(ed, id),
        Confirm::RecoverFile {
            id,
            recovered: RecoveredFile { doc, eol, cleanup },
        } => {
            if ed.buffers().find_by_id(id).is_none() {
                return (ed, None);
            }
            let ed = ed
                .replace_buffer_text(id, |b| b.with_text(doc).set_eol(eol).mark_modified())
                .set_message("Recovered from crash backup");
            (ed, Some(Effect::DeleteRecovery(cleanup)))
        }
    }
}

/// Runs the cleanup action when a `n` answer declines `question`.
#[must_use]
pub fn declined(ed: Editor, question: Confirm) -> (Editor, Option<Effect>) {
    let effect = match question {
        Confirm::RecoverFile { recovered, .. } => Some(Effect::DeleteRecovery(recovered.cleanup)),
        _ => None,
    };
    (ed, effect)
}

#[cfg(test)]
mod tests {
    use alloc::borrow::ToOwned;
    use alloc::vec::Vec;

    use super::*;
    use crate::commands::file::{find_file, save_buffer, toggle_eol, write_file};
    use crate::config::{Config, Setting, Value};
    use crate::effect::{Effects, StatOutcome, WriteRequest};
    use crate::eol::{Eol, EolStreamDecoder};
    use crate::file::{Backing, DiskCheckpoint, DiskState, FilePath, ReadOutcome};
    use crate::test_support::{checkpoint, encoded_bytes, file_buffer};
    use crate::{Doc, Event, Mode, step};

    fn known(size: u64) -> DiskState {
        checkpoint(size).into()
    }

    fn opened_missing_file() -> Editor {
        step(
            Editor::default(),
            Event::FileRead {
                target: ReadTarget::Open {
                    line: None,
                    show: true,
                },
                path: FilePath::resolve("", "f.txt"),
                result: Ok(ReadOutcome::Missing),
            },
        )
        .0
    }

    fn expect_write(effect: Option<Effect>) -> WriteRequest {
        let Some(Effect::WriteFile(request)) = effect else {
            panic!("expected WriteFile, got {effect:?}");
        };
        request
    }

    fn stat_for_write(ed: Editor, input: &str) -> (Editor, StatTarget, FilePath) {
        let (ed, effect) = write_file(ed, input);
        let Some(Effect::StatDisk { target, path }) = effect else {
            panic!("expected StatDisk, got {effect:?}");
        };
        (ed, target, path)
    }

    fn loaded(checkpoint: Option<DiskCheckpoint>, raw: &[u8]) -> ReadOutcome {
        let (doc, eol) = EolStreamDecoder::new()
            .try_push_chunk(raw)
            .unwrap()
            .try_finish()
            .unwrap();
        ReadOutcome::Loaded {
            doc,
            checkpoint,
            eol,
        }
    }

    fn apply_read(
        ed: Editor,
        target: ReadTarget,
        path: FilePath,
        result: Result<ReadOutcome, String>,
    ) -> (Editor, Effects) {
        step(
            ed,
            Event::FileRead {
                target,
                path,
                result,
            },
        )
    }

    #[test]
    fn failed_disk_inspection_blocks_save_and_save_as() {
        for save_as in [false, true] {
            let ed = file_buffer(Editor::default(), b"abc", Eol::Lf);
            let (ed, effect) = if save_as {
                let (ed, target, path) = stat_for_write(ed, "other.txt");
                (ed, Some(Effect::StatDisk { target, path }))
            } else {
                save_buffer(ed)
            };
            let Some(Effect::StatDisk { target, path }) = effect else {
                panic!("expected a save destination inspection");
            };
            let (ed, effects) = step(
                ed,
                Event::Disk {
                    target,
                    path,
                    outcome: StatOutcome::Failed("permission denied".into()),
                },
            );
            assert!(effects.is_empty());
            assert_eq!(ed.mode(), &Mode::normal());
            assert!(ed.message().contains("permission denied"));
        }
    }

    #[test]
    fn late_save_as_cannot_rebind_to_a_newly_visited_path() {
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf)
            .with_current_buffer(Buffer::mark_modified);
        let writer = ed.buffer().clone();
        let path = FilePath::resolve("", "g.txt");
        let (ed, effect) = disk_inspected(
            ed,
            StatTarget::SaveAs(writer.id()),
            path.clone(),
            StatOutcome::Missing,
        );
        let request = expect_write(effect);
        let (ed, owner) = ed.add_buffer(
            "g.txt",
            Doc::from_bytes(b"other"),
            Backing::File {
                path: path.clone(),
                disk: known(5),
            },
        );
        let visited = ed.buffer_by_id(owner).clone();
        let (ed, fx) = step(
            ed,
            Event::Written {
                request: request.clone(),
                result: Ok((checkpoint(3), writer.write_revision())),
            },
        );
        assert!(fx.is_empty());
        assert_eq!(ed.buffer(), &writer);
        assert_eq!(ed.buffer_by_id(owner), &visited);
    }

    #[test]
    fn write_file_failure_keeps_backing_and_wal() {
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf);
        let before = ed.buffer().backing().clone();
        let (ed, effect) = write_file(ed, "missing/b.txt");
        let Some(Effect::StatDisk { target, path }) = effect else {
            panic!("expected StatDisk, got {effect:?}");
        };
        let (ed, effect) = disk_inspected(ed, target, path, StatOutcome::Missing);
        let request = expect_write(effect);
        let (ed, fx) = step(
            ed,
            Event::Written {
                request: request.clone(),
                result: Err("denied".to_owned()),
            },
        );
        assert_eq!(fx, [] as [Effect; 0]);
        assert_eq!(ed.message(), "Save failed: denied");
        assert_eq!(*ed.buffer().backing(), before);
        assert_eq!(ed.buffer().name(), "f.txt");
    }

    #[test]
    fn write_file_success_moves_backing_then_removes_old_wal() {
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf);
        let (stat_ed, effect) = write_file(ed.clone(), "b.txt");
        let Some(Effect::StatDisk { target, path }) = effect else {
            panic!("expected StatDisk, got {effect:?}");
        };
        let (ed, effect) = disk_inspected(stat_ed, target, path, StatOutcome::Missing);
        let request = expect_write(effect);
        assert_eq!(request.path().as_str(), "b.txt");

        let disk = checkpoint(3);
        let result = Ok((disk, ed.buffer().write_revision()));
        let (ed, fx) = step(
            ed,
            Event::Written {
                request: request.clone(),
                result,
            },
        );
        assert_eq!(fx, [] as [Effect; 0]);
        assert_eq!(
            *ed.buffer().backing(),
            Backing::File {
                path: FilePath::resolve("", "b.txt"),
                disk: disk.into()
            }
        );
        assert_eq!(ed.buffer().name(), "b.txt");
        assert!(!ed.buffer().modified());
        assert_eq!(ed.message(), "Wrote b.txt");
    }

    #[test]
    fn write_file_to_existing_unvisited_file_asks() {
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf);
        let id = ed.window().buffer;
        let (ed, target, path) = stat_for_write(ed, "other.txt");
        assert_eq!(target, StatTarget::SaveAs(id));

        let (ed, effect) = disk_inspected(ed, target, path, StatOutcome::Present(checkpoint(9)));
        assert_eq!(effect, None);
        assert!(matches!(
            ed.mode(),
            Mode::Confirm { kind, .. } if *kind == Confirm::OverwriteFile {
                id,
                path: FilePath::resolve("", "other.txt")
            }
        ));
        assert_eq!(ed.message(), "File other.txt exists; overwrite? (y or n)");
    }

    #[test]
    fn write_file_to_missing_path_writes() {
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf);
        let (ed, target, path) = stat_for_write(ed, "other.txt");
        let (_, effect) = disk_inspected(ed, target, path, StatOutcome::Missing);
        assert!(
            matches!(effect, Some(Effect::WriteFile(request)) if request.path().as_str() == "other.txt")
        );
    }

    #[test]
    fn save_as_refuses_a_destination_claimed_before_the_stat_reply() {
        for outcome in [StatOutcome::Missing, StatOutcome::Present(checkpoint(9))] {
            let ed = file_buffer(Editor::default(), b"abc", Eol::Lf);
            let (ed, target, path) = stat_for_write(ed, "other.txt");
            let (ed, _) = ed.add_buffer(
                "other.txt",
                Doc::from_bytes(b"other"),
                Backing::File {
                    path: path.clone(),
                    disk: DiskState::Unknown,
                },
            );
            let (ed, fx) = step(
                ed,
                Event::Disk {
                    target,
                    path,
                    outcome,
                },
            );
            assert!(fx.is_empty());
            assert_eq!(ed.mode(), &Mode::normal());
            assert_eq!(ed.message(), "Buffer other.txt is visiting other.txt");
        }
    }

    #[test]
    fn save_as_refuses_a_destination_claimed_during_confirmation() {
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf);
        let (ed, target, path) = stat_for_write(ed, "other.txt");
        let state = known(9);
        let (ed, _) = step(
            ed,
            Event::Disk {
                target,
                path: path.clone(),
                outcome: StatOutcome::Present(checkpoint(9)),
            },
        );
        assert!(matches!(ed.mode(), Mode::Confirm { .. }));
        let (ed, _) = ed.add_buffer(
            "other.txt",
            Doc::from_bytes(b"other"),
            Backing::File { path, disk: state },
        );
        let (ed, fx) = step(ed, Event::Key(crate::Key::plain(crate::Code::Char('y'))));
        assert!(fx.is_empty());
        assert_eq!(ed.mode(), &Mode::normal());
        assert_eq!(ed.message(), "Buffer other.txt is visiting other.txt");
    }

    #[test]
    fn save_stat_for_old_binding_cannot_write_to_new_binding() {
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf);
        let (ed, effect) = save_buffer(ed);
        let Some(Effect::StatDisk { target, path }) = effect else {
            panic!("expected a save stat");
        };
        let ed = ed.with_current_buffer(|b| {
            b.set_backing(Backing::File {
                path: FilePath::resolve("", "other.txt"),
                disk: known(9),
            })
        });
        let (ed, effect) = disk_inspected(ed, target, path, StatOutcome::Present(checkpoint(9)));
        assert_eq!(effect, None);
        assert_eq!(ed.mode(), &Mode::normal());
    }

    #[test]
    fn confirming_old_binding_cannot_write_to_new_binding() {
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf);
        let (ed, target, path) = stat_for_write(ed, "f.txt");
        let (ed, effect) = disk_inspected(ed, target, path, StatOutcome::Present(checkpoint(9)));
        assert_eq!(effect, None);
        assert!(matches!(ed.mode(), Mode::Confirm { .. }));
        let ed = ed.with_current_buffer(|b| {
            b.set_backing(Backing::File {
                path: FilePath::resolve("", "other.txt"),
                disk: known(9),
            })
        });
        let (ed, fx) = step(ed, Event::Key(crate::Key::plain(crate::Code::Char('y'))));
        assert!(fx.is_empty());
        assert_eq!(ed.mode(), &Mode::normal());
    }

    #[test]
    fn same_path_cannot_write_again_until_the_pending_write_replies() {
        let ed = opened_missing_file();
        let id = ed.buffer().id();
        let path = FilePath::resolve("", "f.txt");
        let (ed, effect) =
            disk_inspected(ed, StatTarget::Save(id), path.clone(), StatOutcome::Missing);
        let request = expect_write(effect);
        let (ed, effect) = disk_inspected(
            ed,
            StatTarget::SaveAs(id),
            path.clone(),
            StatOutcome::Missing,
        );
        assert_eq!(effect, None);

        let (ed, _) = step(
            ed,
            Event::Written {
                request: request.clone(),
                result: Err("write failed".into()),
            },
        );
        let (ed, effect) = disk_inspected(ed, StatTarget::Save(id), path, StatOutcome::Missing);
        let retry = expect_write(effect);
        let revision = ed.buffer().write_revision();
        let (ed, _) = step(
            ed,
            Event::Written {
                request: request.clone(),
                result: Ok((checkpoint(3), revision)),
            },
        );
        assert!(ed.is_write_pending(&retry));
        assert_eq!(ed.buffer().backing().disk(), DiskState::Missing);
    }

    #[test]
    fn late_own_file_save_cannot_undo_a_completed_save_as() {
        let ed = opened_missing_file();
        let id = ed.buffer().id();
        let old_path = FilePath::resolve("", "f.txt");
        let new_path = FilePath::resolve("", "other.txt");
        let revision = ed.buffer().write_revision();
        let (ed, effect) = disk_inspected(ed, StatTarget::Save(id), old_path, StatOutcome::Missing);
        let old_request = expect_write(effect);
        let (ed, effect) = disk_inspected(
            ed,
            StatTarget::SaveAs(id),
            new_path.clone(),
            StatOutcome::Missing,
        );
        let new_request = expect_write(effect);
        let old_reply = Event::Written {
            request: old_request.clone(),
            result: Ok((checkpoint(3), revision)),
        };
        let (ed, _) = step(
            ed,
            Event::Written {
                request: new_request.clone(),
                result: Ok((checkpoint(3), revision)),
            },
        );
        let saved_as = ed.buffer().clone();
        assert_eq!(saved_as.backing().resolved_path(), Some(&new_path));
        let (ed, fx) = step(ed, old_reply);
        assert!(fx.is_empty());
        assert_eq!(ed.buffer(), &saved_as);
    }

    #[test]
    fn closed_buffer_ignores_pending_save_stat() {
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf);
        let (ed, effect) = save_buffer(ed);
        let Some(Effect::StatDisk { target, path }) = effect else {
            panic!("expected a save stat");
        };
        let ed = ed.kill_buffer_id(target.id());
        let new_buffer = ed.buffer().clone();
        for outcome in [
            StatOutcome::Missing,
            StatOutcome::Present(checkpoint(3)),
            StatOutcome::Failed("permission denied".into()),
        ] {
            let (next, fx) = step(
                ed.clone(),
                Event::Disk {
                    target,
                    path: path.clone(),
                    outcome,
                },
            );
            assert!(fx.is_empty());
            assert_eq!(next.buffer(), &new_buffer);
            assert_eq!(next.message(), ed.message());
        }
    }

    #[test]
    fn closed_buffer_ignores_successful_write_reply() {
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf);
        let id = ed.buffer().id();
        let request = WriteRequest::save(id, FilePath::resolve("", "f.txt"));
        let (ed, _) = ed.begin_write(request.clone());
        let reply = Event::Written {
            request: request.clone(),
            result: Ok((checkpoint(3), ed.buffer().write_revision())),
        };
        let ed = ed.kill_buffer_id(id);
        let new_buffer = ed.buffer().clone();
        let (ed, fx) = step(ed, reply);
        assert!(fx.is_empty());
        assert_eq!(ed.buffer(), &new_buffer);
        assert!(!ed.is_write_pending(&request));
    }

    #[test]
    fn write_reply_without_checkpoint_does_not_reconcile_the_buffer() {
        for destination in ["f.txt", "other.txt"] {
            let ed = file_buffer(Editor::default(), b"abc", Eol::Lf).insert_at(0, b"x");
            let before = ed.buffer().clone();
            let request = WriteRequest::new(
                before.id(),
                before.backing().resolved_path().cloned(),
                FilePath::resolve("", destination),
            );
            let (ed, _) = ed.begin_write(request.clone());
            let (ed, fx) = step(
                ed,
                Event::Written {
                    request: request.clone(),
                    result: Err(format!(
                        "wrote {destination}, but disk metadata is unavailable"
                    )),
                },
            );
            assert!(fx.is_empty());
            assert!(!ed.is_write_pending(&request));
            assert_eq!(ed.buffer(), &before);
        }
    }

    #[test]
    fn stale_save_reply_keeps_later_text_and_eol_edits_dirty() {
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf).insert_at(0, b"x");
        let id = ed.buffer().id();
        let request = WriteRequest::save(id, FilePath::resolve("", "f.txt"));
        let (ed, _) = ed.begin_write(request.clone());
        let disk = checkpoint(4);
        let written = Event::Written {
            request,
            result: Ok((disk, ed.buffer().write_revision())),
        };
        for updated in [ed.clone().insert_at(0, b"y"), toggle_eol(ed)] {
            let doc = updated.buffer().text().clone();
            let eol = updated.buffer().eol();
            let (ed, fx) = step(updated, written.clone());
            assert!(fx.is_empty());
            assert_eq!(ed.buffer().text(), &doc);
            assert_eq!(ed.buffer().eol(), eol);
            assert!(ed.buffer().modified());
            assert_eq!(ed.buffer().backing().disk(), disk.into());
        }
    }

    #[test]
    fn save_reply_to_own_path_preserves_undo_storage() {
        use crate::undo::Edit;

        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf);
        let (ed, applied) = ed.apply(Edit::insert(0, b"x"));
        assert!(applied.is_some());
        let id = ed.buffer().id();
        let before = ed.buffer().undo().groups()[0].edits().as_ptr();
        let request = WriteRequest::save(id, FilePath::resolve("", "f.txt"));
        let (ed, _) = ed.begin_write(request.clone());
        let result = Ok((checkpoint(4), ed.buffer().write_revision()));
        let ed = ed.finish_write(request.clone(), result);
        assert!(!ed.is_write_pending(&request));
        assert!(!ed.buffer().modified());
        assert_eq!(ed.buffer().backing().disk(), known(4));
        assert_eq!(ed.buffer().undo().groups()[0].edits().as_ptr(), before);
    }

    #[test]
    fn save_reply_to_new_path_preserves_undo_storage() {
        use crate::undo::Edit;

        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf);
        let (ed, applied) = ed.apply(Edit::insert(0, b"x"));
        assert!(applied.is_some());
        let id = ed.buffer().id();
        let before = ed.buffer().undo().groups()[0].edits().as_ptr();
        let path = FilePath::resolve("", "other.txt");
        let result = Ok((checkpoint(4), ed.buffer().write_revision()));
        let request = WriteRequest::new(
            id,
            ed.buffer().backing().resolved_path().cloned(),
            path.clone(),
        );
        let (ed, _) = ed.begin_write(request.clone());
        let ed = ed.finish_write(request, result);
        assert_eq!(ed.buffer().name(), "other.txt");
        assert_eq!(ed.buffer().backing().resolved_path(), Some(&path));
        assert_eq!(ed.buffer().backing().disk(), known(4));
        assert!(!ed.buffer().modified());
        assert_eq!(ed.buffer().undo().groups()[0].edits().as_ptr(), before);
    }

    #[test]
    fn write_file_to_own_path_uses_save_check() {
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf).with_current_buffer(|b| {
            b.set_backing(Backing::File {
                path: FilePath::resolve("", "f.txt"),
                disk: known(3),
            })
        });
        let (ed, target, path) = stat_for_write(ed, "f.txt");

        let (same, effect) = disk_inspected(
            ed.clone(),
            target,
            path.clone(),
            StatOutcome::Present(checkpoint(3)),
        );
        assert!(matches!(effect, Some(Effect::WriteFile(_))));
        assert!(matches!(same.mode(), Mode::Normal { .. }));

        let (changed, effect) =
            disk_inspected(ed, target, path, StatOutcome::Present(checkpoint(4)));
        assert_eq!(effect, None);
        assert!(matches!(
            changed.mode(),
            Mode::Confirm {
                kind: Confirm::SaveExternal { .. },
                ..
            }
        ));
    }

    #[test]
    fn overwrite_confirmation_yes_writes_to_the_asked_path() {
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf);
        let id = ed.window().buffer;
        let path = FilePath::resolve("", "other.txt");
        let question = Confirm::OverwriteFile {
            id,
            path: path.clone(),
        };
        let (ed, effect) = confirmed(ed, question);
        let request = expect_write(effect);
        assert_eq!(request.id(), id);
        assert_eq!(request.source_path(), Some(&FilePath::resolve("", "f.txt")));
        assert_eq!(request.path(), &path);
        assert_eq!(ed.buffer().name(), "f.txt");
    }

    #[test]
    fn save_of_missing_opened_file_asks_when_created_externally_and_writes_when_missing() {
        let ed = opened_missing_file();
        let id = ed.window().buffer;
        let (asked, effect) = disk_inspected(
            ed.clone(),
            StatTarget::Save(id),
            FilePath::resolve("", "f.txt"),
            StatOutcome::Present(checkpoint(5)),
        );
        assert_eq!(effect, None);
        assert!(matches!(
            asked.mode(),
            Mode::Confirm {
                kind: Confirm::SaveExternal { .. },
                ..
            }
        ));

        let (_, effect) = disk_inspected(
            ed,
            StatTarget::Save(id),
            FilePath::resolve("", "f.txt"),
            StatOutcome::Missing,
        );
        assert!(matches!(effect, Some(Effect::WriteFile(_))));
    }

    #[test]
    fn confirmed_kill_modified_ignores_closed_buffer() {
        let (ed, id) = Editor::default().add_buffer("tmp", Doc::from_bytes(b"abc"), Backing::None);
        let ed = ed.with_buffer(id, Buffer::mark_modified).kill_buffer_id(id);
        let before = ed.buffer().clone();
        let (ed, effect) = confirmed(ed, Confirm::KillModified(id));
        assert_eq!(effect, None);
        assert_eq!(ed.buffer(), &before);
    }

    #[test]
    fn confirmed_recover_file_ignores_closed_buffer() {
        use crate::effect::{RecoveredFile, RecoveryCleanup};

        let (ed, id) = Editor::default().add_buffer("f.txt", Doc::default(), Backing::None);
        let ed = ed.kill_buffer_id(id);
        let before = ed.buffer().clone();
        let recovered = RecoveredFile {
            doc: Doc::from_bytes(b"recovered"),
            eol: Eol::Lf,
            cleanup: RecoveryCleanup::new::<()>(Vec::new()),
        };
        let (ed, effect) = confirmed(ed, Confirm::RecoverFile { id, recovered });
        assert_eq!(effect, None);
        assert_eq!(ed.buffer(), &before);
    }

    #[test]
    fn opening_a_missing_path_uses_the_default_eol_and_records_absence() {
        let ed = Editor::new(
            Config::default()
                .set(Setting::DefaultEol, Value::Str("crlf".into()))
                .unwrap(),
        );
        let path = FilePath::resolve("", "new.txt");
        let (ed, fx) = apply_read(
            ed,
            ReadTarget::Open {
                line: None,
                show: true,
            },
            path.clone(),
            Ok(ReadOutcome::Missing),
        );
        assert_eq!(ed.buffer().eol(), Eol::Crlf);
        assert_eq!(ed.buffer().text().total_bytes(), 0);
        assert_eq!(
            ed.buffer().backing(),
            &Backing::File {
                path: path.clone(),
                disk: DiskState::Missing
            }
        );
        assert_eq!(
            fx,
            [Effect::ProbeRecovery {
                id: ed.buffer().id(),
                path
            }]
        );
    }

    #[test]
    fn saving_to_a_missing_path_requires_a_confirmed_missing_baseline() {
        use crate::effect::{StatOutcome, StatTarget};

        let path = FilePath::resolve("", "new.txt");
        for (read, should_write) in [(loaded(None, b"old"), false), (ReadOutcome::Missing, true)] {
            let (ed, _) = apply_read(
                Editor::default(),
                ReadTarget::Open {
                    line: None,
                    show: true,
                },
                path.clone(),
                Ok(read),
            );
            let id = ed.buffer().id();
            let (ed, effects) = step(
                ed,
                Event::Disk {
                    target: StatTarget::Save(id),
                    path: path.clone(),
                    outcome: StatOutcome::Missing,
                },
            );
            if should_write {
                assert!(
                    matches!(effects.as_slice(), [Effect::WriteFile(request)] if request.path() == &path)
                );
            } else {
                assert!(effects.is_empty());
                assert!(matches!(
                    ed.mode(),
                    Mode::Confirm {
                        kind: Confirm::SaveExternal { .. },
                        ..
                    }
                ));
            }
        }
    }

    #[test]
    fn opened_files_normalize_eol_and_encode_with_the_detected_mode() {
        type Case<'a> = (&'a [u8], Eol, &'a [u8], &'a [u8]);
        let cases: &[Case<'_>] = &[
            (
                b"a\r\nb\r\nc\n",
                Eol::Crlf,
                b"a\nb\nc\n",
                b"a\r\nb\r\nc\r\n",
            ),
            (b"a\r\nb\n", Eol::Lf, b"a\nb\n", b"a\nb\n"),
            (b"a\r\nb\r\n", Eol::Crlf, b"a\nb\n", b"a\r\nb\r\n"),
        ];
        for &(raw, expected_eol, expected_doc, expected_encoded) in cases {
            let read = loaded(None, raw);
            let target = ReadTarget::Open {
                line: None,
                show: false,
            };
            let (ed, _) = apply_read(
                Editor::default(),
                target,
                FilePath::resolve("", "f.txt"),
                Ok(read),
            );
            let id = ed.buffers().iter().last().unwrap().id();
            assert_eq!(ed.buffer_by_id(id).eol(), expected_eol);
            assert_eq!(*ed.buffer_by_id(id).text(), Doc::from_bytes(expected_doc));
            assert!(!ed.buffer_by_id(id).modified());
            assert_eq!(encoded_bytes(&ed, id), expected_encoded);
        }
    }

    #[test]
    fn revert_picks_up_line_endings_from_disk() {
        let ed = file_buffer(Editor::default(), b"a\nb\n", Eol::Lf);
        let id = ed.window().buffer;
        let read = loaded(None, b"a\r\nb\r\n");
        let (ed, _) = apply_read(
            ed,
            ReadTarget::Revert(id),
            FilePath::resolve("", "f.txt"),
            Ok(read),
        );
        assert_eq!(ed.buffer().eol(), Eol::Crlf);
        assert_eq!(encoded_bytes(&ed, id), b"a\r\nb\r\n");
    }

    #[test]
    fn closed_buffer_ignores_successful_revert_reply() {
        let ed = file_buffer(Editor::default(), b"old\n", Eol::Lf);
        let id = ed.buffer().id();
        let path = ed.buffer().backing().resolved_path().unwrap().clone();
        let ed = ed.kill_buffer_id(id);
        let new_buffer = ed.buffer().clone();
        let (ed, fx) = apply_read(ed, ReadTarget::Revert(id), path, Ok(loaded(None, b"new\n")));
        assert!(fx.is_empty());
        assert_eq!(ed.buffer(), &new_buffer);
    }

    #[test]
    fn revert_reply_for_a_different_path_does_not_replace_the_buffer() {
        let ed = file_buffer(Editor::default(), b"current\n", Eol::Lf);
        let before = ed.buffer().clone();
        let read = loaded(None, b"old\r\n");
        let (ed, fx) = apply_read(
            ed,
            ReadTarget::Revert(before.id()),
            FilePath::resolve("", "old.txt"),
            Ok(read),
        );
        assert!(fx.is_empty());
        assert_eq!(ed.buffer(), &before);
    }

    #[test]
    fn oversized_open_creates_no_buffer() {
        let ed = Editor::new(
            Config::default()
                .set(Setting::MaxFileSize, Value::Int(4))
                .unwrap(),
        );
        let count = ed.buffers().iter().count();
        let read = ReadOutcome::TooLarge {
            len: 10,
            max_size: 4,
        };
        let target = ReadTarget::Open {
            line: None,
            show: true,
        };
        let (ed, fx) = apply_read(ed, target, FilePath::resolve("", "big.txt"), Ok(read));
        assert_eq!(ed.buffers().iter().count(), count);
        assert_eq!(ed.message(), "File too large: 10 bytes (max-file-size 4)");
        assert_eq!(fx, [] as [Effect; 0]);
    }

    #[test]
    fn oversized_revert_keeps_buffer_and_wal() {
        let ed = file_buffer(
            Editor::new(
                Config::default()
                    .set(Setting::MaxFileSize, Value::Int(4))
                    .unwrap(),
            ),
            b"ab",
            Eol::Lf,
        )
        .with_current_buffer(Buffer::mark_modified);
        let id = ed.window().buffer;
        let read = ReadOutcome::TooLarge {
            len: 10,
            max_size: 4,
        };
        let (ed, fx) = apply_read(
            ed,
            ReadTarget::Revert(id),
            FilePath::resolve("", "f.txt"),
            Ok(read),
        );
        assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"ab"));
        assert!(ed.buffer().modified());
        assert_eq!(ed.message(), "File too large: 10 bytes (max-file-size 4)");
        assert_eq!(fx, [] as [Effect; 0]);
    }

    #[test]
    fn successful_revert_reloads_text() {
        let ed = file_buffer(Editor::default(), b"a\nb\n", Eol::Lf);
        let id = ed.window().buffer;
        let read = loaded(None, b"x\n");
        let (ed, fx) = apply_read(
            ed,
            ReadTarget::Revert(id),
            FilePath::resolve("", "f.txt"),
            Ok(read),
        );
        assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"x\n"));
        assert_eq!(fx, [] as [Effect; 0]);
    }

    #[test]
    fn open_of_visited_or_parent_spelled_path_reuses_buffer() {
        let ed = Editor::default().with_cwd("/w".to_owned());
        let ed = ed.with_current_buffer(|b| {
            b.with_text(Doc::from_bytes(b"abc"))
                .set_name("a.txt")
                .set_backing(Backing::File {
                    path: FilePath::resolve("/w", "a.txt"),
                    disk: DiskState::Unknown,
                })
                .mark_clean()
        });
        let count = ed.buffers().len();
        let path = ed.resolve_path("../w/a.txt");
        let (ed, effect) = request_open(ed, path.clone(), NonZeroUsize::new(2), false);
        assert_eq!(effect, None);
        assert_eq!(ed.buffer().saved_point(), 0);

        let (ed, effect) = find_file(ed, "../w/a.txt");
        assert_eq!(ed.buffers().len(), count);
        assert_eq!(effect, None);

        for result in [Err("read failed".to_owned()), Ok(loaded(None, b"late"))] {
            let (ed, fx) = apply_read(
                ed.clone(),
                ReadTarget::Open {
                    line: None,
                    show: true,
                },
                path.clone(),
                result,
            );
            assert_eq!(ed.buffers().len(), count);
            assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"abc"));
            assert_eq!(ed.message(), "");
            assert_eq!(fx, [] as [Effect; 0]);
        }
    }

    #[test]
    fn read_response_uses_the_requested_path_without_resolving_again() {
        let ed = Editor::default().with_cwd("project".to_owned());
        let (ed, effect) = find_file(ed, "note.txt");
        let Some(Effect::ReadFile { target, path, .. }) = effect else {
            panic!("expected a file read");
        };
        assert_eq!(path.as_str(), "project/note.txt");
        let (ed, fx) = apply_read(ed, target, path.clone(), Ok(ReadOutcome::Missing));
        assert_eq!(ed.buffer().file_path(), Some(path.as_str()));
        assert_eq!(
            fx,
            [Effect::ProbeRecovery {
                id: ed.buffer().id(),
                path: path.clone()
            }]
        );
    }

    #[test]
    fn revert_of_deleted_file_keeps_buffer_and_wal() {
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf)
            .with_current_buffer(Buffer::mark_modified);
        let id = ed.window().buffer;
        let (ed, fx) = apply_read(
            ed,
            ReadTarget::Revert(id),
            FilePath::resolve("", "f.txt"),
            Ok(ReadOutcome::Missing),
        );
        assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"abc"));
        assert!(ed.buffer().modified());
        assert_eq!(ed.message(), "Revert failed: f.txt does not exist");
        assert_eq!(fx, [] as [Effect; 0]);
    }

    #[test]
    fn open_emits_probe_recovery_and_confirm_handles_yes_no_cancel() {
        use crate::effect::{RecoveredFile, RecoveryCleanup};
        use crate::file::DiskCheckpoint;
        use crate::keymap::{Code, Key};
        use core::time::Duration;

        let checkpoint = DiskCheckpoint {
            mtime: Duration::from_secs(10),
            size: 4,
        };
        let disk = DiskState::Known(checkpoint);
        let read = loaded(Some(checkpoint), b"disk");
        let (ed, fx) = apply_read(
            Editor::default(),
            ReadTarget::Open {
                line: None,
                show: true,
            },
            FilePath::resolve("", "/w/note.txt"),
            Ok(read),
        );
        let id = ed.buffer().id();
        assert_eq!(
            fx,
            [Effect::ProbeRecovery {
                id,
                path: FilePath::resolve("", "/w/note.txt"),
            }]
        );

        let cleanup = RecoveryCleanup::new::<()>(Vec::new());
        let rec = RecoveredFile {
            doc: Doc::from_bytes(b"recovered"),
            eol: Eol::Crlf,
            cleanup: cleanup.clone(),
        };
        let (ed, fx) = step(
            ed,
            Event::RecoveryProbed {
                id,
                result: Ok(Some(rec)),
            },
        );
        assert_eq!(fx, [] as [Effect; 0]);
        assert!(matches!(
            ed.mode(),
            Mode::Confirm {
                kind: Confirm::RecoverFile { .. },
                ..
            }
        ));

        let (ed_cancel, fx_cancel) = step(ed.clone(), Event::Key(Key::ctrl('g')));
        assert_eq!(*ed_cancel.buffer().text(), Doc::from_bytes(b"disk"));
        assert!(!ed_cancel.buffer().modified());
        assert_eq!(fx_cancel, [] as [Effect; 0]);

        let (ed_no, fx_no) = step(ed.clone(), Event::Key(Key::plain(Code::Char('n'))));
        assert_eq!(*ed_no.buffer().text(), Doc::from_bytes(b"disk"));
        assert!(!ed_no.buffer().modified());
        assert_eq!(fx_no, [Effect::DeleteRecovery(cleanup.clone())]);

        let (ed_yes, fx_yes) = step(ed, Event::Key(Key::plain(Code::Char('y'))));
        assert_eq!(*ed_yes.buffer().text(), Doc::from_bytes(b"recovered"));
        assert_eq!(ed_yes.buffer().eol(), Eol::Crlf);
        assert!(ed_yes.buffer().modified());
        assert_eq!(ed_yes.buffer().backing().disk(), disk);
        assert_eq!(fx_yes, [Effect::DeleteRecovery(cleanup)]);
    }

    #[test]
    fn pending_recoveries_keep_order_and_skip_killed_buffers() {
        use crate::effect::{RecoveredFile, RecoveryCleanup};
        use crate::keymap::{Code, Key};

        let (ed, first) = Editor::default().add_buffer("first", Doc::default(), Backing::None);
        let (ed, killed) = ed.add_buffer("killed", Doc::default(), Backing::None);
        let (ed, next) = ed.add_buffer("next", Doc::default(), Backing::None);
        let (mut ed, last) = ed.add_buffer("last", Doc::default(), Backing::None);
        let next_cleanup = RecoveryCleanup::new::<()>(Vec::new());
        let active_recovery = |ed: &Editor| match ed.mode() {
            Mode::Confirm {
                kind: Confirm::RecoverFile { id, .. },
                ..
            } => Some(*id),
            _ => None,
        };
        for id in [first, killed, next, last] {
            let (updated, fx) = step(
                ed,
                Event::RecoveryProbed {
                    id,
                    result: Ok(Some(RecoveredFile {
                        doc: Doc::from_bytes(b"recovered"),
                        eol: Eol::Lf,
                        cleanup: if id == next {
                            next_cleanup.clone()
                        } else {
                            RecoveryCleanup::new::<()>(Vec::new())
                        },
                    })),
                },
            );
            ed = updated;
            assert!(fx.is_empty());
            assert_eq!(active_recovery(&ed), Some(first));
        }
        let ed = ed.kill_buffer_id(killed);

        let (ed, fx) = step(ed, Event::Key(Key::plain(Code::Char('?'))));
        assert!(fx.is_empty());
        assert_eq!(active_recovery(&ed), Some(first));

        let (ed, fx) = step(ed, Event::Key(Key::ctrl('g')));
        assert!(fx.is_empty());
        assert_eq!(active_recovery(&ed), Some(next));

        let (ed, fx) = step(ed, Event::Key(Key::plain(Code::Char('n'))));
        assert_eq!(fx, [Effect::DeleteRecovery(next_cleanup)]);
        assert_eq!(active_recovery(&ed), Some(last));

        let (ed, fx) = step(ed, Event::Key(Key::plain(Code::Esc)));
        assert!(fx.is_empty());
        assert_eq!(ed.mode(), &Mode::normal());
    }
}
