//! File operations: the save check flow, writing, and confirmation (docs/context.md §3.1, §4.2).
//! Reading and opening files is in `load`.

use crate::buffer::{Buffer, BufferId};
use crate::commands::load::revert_now;
use crate::editor::{Confirm, Editor};
use crate::effect::{Effect, Effects, RecoveredFile, StatOutcome, StatTarget, WriteRequest};
use crate::file::{DiskState, FilePath};
use crate::undo::Edit;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

/// Saves the current buffer. A file-backed buffer asks the shell for its disk state first
/// (`StatDisk`); `disk_inspected` then applies the external-change check (I-04).
pub fn save_buffer(ed: Editor) -> (Editor, Option<Effect>) {
    let id = ed.window().buffer;
    match ed.buffer_by_id(id).backing().resolved_path().cloned() {
        None => (ed.set_message("No file is visiting this buffer"), None),
        Some(path) => (
            ed,
            Some(Effect::StatDisk {
                target: StatTarget::Save(id),
                path,
            }),
        ),
    }
}

pub fn save_buffers_kill_emacs(ed: Editor) -> Editor {
    let names: Vec<&str> = ed
        .buffers()
        .iter()
        .filter(|b| b.modified())
        .map(Buffer::name)
        .collect();
    if names.is_empty() {
        ed.set_quit(true)
    } else {
        const SHOWN: usize = 3;
        let mut list = names[..names.len().min(SHOWN)].join(", ");
        if names.len() > SHOWN {
            let _ = write!(list, " +{}", names.len() - SHOWN);
        }
        let question = format!("Modified: {list}; quit anyway? (y or n)");
        ed.confirm(Confirm::QuitUnsaved, question)
    }
}

/// Applies the inspection of a save destination (I-04).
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
    fx: Effects,
) -> (Editor, Effects) {
    let id = target.id();
    let Some(buffer) = ed.buffers().find_by_id(id) else {
        return (ed, fx);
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
                fx,
            );
        }
    };
    let source = buffer.backing().resolved_path();
    let own = source == Some(&path);
    if matches!(target, StatTarget::SaveAs(_)) && !own {
        if let Some(message) = destination_conflict(&ed, id, &path) {
            return (ed.set_message(message), fx);
        }
        if matches!(inspected, DiskState::Known(_)) {
            let message = format!("File {} exists; overwrite? (y or n)", path.as_str());
            let ed = ed.confirm(Confirm::OverwriteFile { id, path }, message);
            return (ed, fx);
        }
        let request = WriteRequest::new(id, source.cloned(), path);
        return ed.begin_write(request, fx);
    }
    if !own {
        return (
            ed.set_message("Save canceled: buffer now visits a different file"),
            fx,
        );
    }
    if buffer.backing().disk() == inspected {
        ed.begin_write(WriteRequest::save(id, path), fx)
    } else {
        let ed = ed.confirm(
            Confirm::SaveExternal { id, path },
            "File changed on disk since it was read; overwrite? (y or n)",
        );
        (ed, fx)
    }
}

/// Runs the action that a yes answer to `question` allows.
#[must_use]
pub fn confirmed(ed: Editor, question: Confirm, fx: Effects) -> (Editor, Effects) {
    match question {
        Confirm::SaveExternal { id, path } => {
            let Some(buffer) = ed.buffers().find_by_id(id) else {
                return (ed, fx);
            };
            if buffer.backing().resolved_path() != Some(&path) {
                return (
                    ed.set_message("Save canceled: buffer now visits a different file"),
                    fx,
                );
            }
            ed.begin_write(WriteRequest::save(id, path), fx)
        }
        Confirm::OverwriteFile { id, path } => {
            let Some(buffer) = ed.buffers().find_by_id(id) else {
                return (ed, fx);
            };
            if let Some(message) = destination_conflict(&ed, id, &path) {
                return (ed.set_message(message), fx);
            }
            let request = WriteRequest::new(id, buffer.backing().resolved_path().cloned(), path);
            ed.begin_write(request, fx)
        }
        Confirm::QuitUnsaved => (ed.set_quit(true), fx),
        Confirm::KillModified(id) => {
            let ed = if ed.buffers().find_by_id(id).is_some() {
                ed.kill_buffer_id(id)
            } else {
                ed
            };
            (ed, fx)
        }
        Confirm::RevertModified(id) => {
            let (ed, effect) = revert_now(ed, id);
            let mut fx = fx;
            fx.extend(effect);
            (ed, fx)
        }
        Confirm::RecoverFile {
            id,
            recovered: RecoveredFile { doc, eol, cleanup },
        } => {
            if ed.buffers().find_by_id(id).is_none() {
                return (ed, fx);
            }
            let mut fx = fx;
            fx.push(Effect::DeleteRecovery(cleanup));
            let ed = ed
                .replace_buffer_text(id, |b| b.with_text(doc).set_eol(eol).mark_modified())
                .set_message("Recovered from crash backup");
            (ed, fx)
        }
    }
}

/// Runs the cleanup action when a `n` answer declines `question`.
#[must_use]
pub fn declined(ed: Editor, question: Confirm, mut fx: Effects) -> (Editor, Effects) {
    if let Confirm::RecoverFile { recovered, .. } = question {
        fx.push(Effect::DeleteRecovery(recovered.cleanup));
    }
    (ed, fx)
}

/// Writes the current buffer to a new file name, binding it only upon success.
pub fn write_file(ed: Editor, input: &str, mut fx: Effects) -> (Editor, Effects) {
    if input.is_empty() {
        return (ed, fx);
    }
    let id = ed.window().buffer;
    let path = ed.resolve_path(input);
    if let Some(message) = destination_conflict(&ed, id, &path) {
        return (ed.set_message(message), fx);
    }
    fx.push(Effect::StatDisk {
        target: StatTarget::SaveAs(id),
        path,
    });
    (ed, fx)
}

/// Another buffer may claim the destination while a stat or confirmation is pending (I-37).
fn destination_conflict(ed: &Editor, id: BufferId, path: &FilePath) -> Option<String> {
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

/// Switches the buffer between LF and CRLF as an undoable edit (I-31). `apply` refuses a
/// read-only buffer and sets its message.
pub fn toggle_eol(ed: Editor) -> Editor {
    let from = ed.buffer().eol();
    let to = from.toggled();
    let (ed, applied) = ed.apply(Edit::SetEol { from, to });
    if applied.is_none() {
        return ed;
    }
    ed.set_message(format!("Line endings: {}", to.label()))
}

#[cfg(test)]
mod tests {
    use alloc::borrow::ToOwned;

    use super::*;
    use crate::effect::ReadTarget;
    use crate::eol::Eol;
    use crate::file::{Backing, DiskCheckpoint, ReadOutcome};
    use crate::test_support::{encoded_bytes, file_buffer};
    use crate::{Doc, Event, Mode, step};

    fn checkpoint(size: u64) -> DiskCheckpoint {
        DiskCheckpoint {
            mtime: core::time::Duration::ZERO,
            size,
        }
    }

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

    fn quit_message(names: &[&str]) -> String {
        let mut ed = Editor::default();
        for name in names {
            let (next, id) = ed.add_buffer(name, Doc::default(), Backing::None);
            ed = next.with_buffer(id, Buffer::mark_modified);
        }
        // The initial `*scratch*` stays clean, so only the named buffers are listed.
        let ed = save_buffers_kill_emacs(ed);
        ed.message().to_owned()
    }

    #[test]
    fn quit_question_names_the_modified_buffers() {
        assert_eq!(
            quit_message(&["a.rs"]),
            "Modified: a.rs; quit anyway? (y or n)"
        );
        assert_eq!(
            quit_message(&["a", "b", "c"]),
            "Modified: a, b, c; quit anyway? (y or n)"
        );
        assert_eq!(
            quit_message(&["a", "b", "c", "d", "e"]),
            "Modified: a, b, c +2; quit anyway? (y or n)"
        );
    }

    #[test]
    fn quit_with_nothing_modified_asks_nothing() {
        let ed = save_buffers_kill_emacs(Editor::default());
        assert!(ed.quit());
    }

    #[test]
    fn toggle_eol_flips_mode_and_changes_encoding() {
        for (initial, expected_eol, expected_bytes) in [
            (Eol::Lf, Eol::Crlf, &b"a\r\nb\r\n"[..]),
            (Eol::Crlf, Eol::Lf, &b"a\nb\n"[..]),
        ] {
            let ed = file_buffer(Editor::default(), b"a\nb\n", initial);
            let id = ed.window().buffer;
            let ed = toggle_eol(ed);
            assert_eq!(ed.buffer().eol(), expected_eol);
            assert!(ed.buffer().modified());
            assert_eq!(encoded_bytes(&ed, id), expected_bytes);
        }
    }

    #[test]
    fn toggling_twice_restores_original_encoding() {
        let ed = file_buffer(Editor::default(), b"a\nb\n", Eol::Lf);
        let id = ed.window().buffer;
        let ed = toggle_eol(toggle_eol(ed));
        assert_eq!(encoded_bytes(&ed, id), b"a\nb\n");
    }

    #[test]
    fn toggle_eol_is_undoable() {
        let ed = file_buffer(Editor::default(), b"a\nb\n", Eol::Lf);
        let ed = toggle_eol(ed);
        assert_eq!(ed.buffer().eol(), Eol::Crlf);
        assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"a\nb\n"));
        let ed = ed.undo_command();
        assert_eq!(ed.buffer().eol(), Eol::Lf);
        assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"a\nb\n"));
    }

    #[test]
    fn read_only_buffer_refuses_toggle() {
        let ed = file_buffer(Editor::default(), b"a\nb\n", Eol::Lf)
            .with_current_buffer(|b| b.set_view_only(true));
        let ed = toggle_eol(ed);
        assert_eq!(ed.buffer().eol(), Eol::Lf);
        assert!(!ed.buffer().modified());
        assert_eq!(ed.message(), "Buffer is read-only");
    }

    #[test]
    fn write_file_to_visited_path_is_refused() {
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf);
        let (ed, _) = ed.add_buffer(
            "g.txt",
            Doc::from_bytes(b"x"),
            Backing::File {
                path: FilePath::resolve("", "g.txt"),
                disk: DiskState::Unknown,
            },
        );
        let before = ed.buffer().backing().clone();

        for path in ["g.txt", "sub/../g.txt"] {
            let (ed, fx) = write_file(ed.clone(), path, Vec::new());
            assert_eq!(fx, [] as [Effect; 0]);
            assert_eq!(ed.message(), "Buffer g.txt is visiting g.txt");
            assert_eq!(*ed.buffer().backing(), before);
        }
    }

    #[test]
    fn late_save_as_cannot_rebind_to_a_newly_visited_path() {
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf)
            .with_current_buffer(Buffer::mark_modified);
        let writer = ed.buffer().clone();
        let path = FilePath::resolve("", "g.txt");
        let (ed, effects) = disk_inspected(
            ed,
            StatTarget::SaveAs(writer.id()),
            path.clone(),
            StatOutcome::Missing,
            Vec::new(),
        );
        let [Effect::WriteFile(request)] = effects.as_slice() else {
            panic!("expected a save-as write");
        };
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
        let (ed, fx) = write_file(ed, "missing/b.txt", Vec::new());
        let [Effect::StatDisk { target, path }] = fx.as_slice() else {
            panic!("expected StatDisk, got {fx:?}");
        };
        let (ed, fx) = disk_inspected(ed, *target, path.clone(), StatOutcome::Missing, Vec::new());
        let [Effect::WriteFile(request)] = fx.as_slice() else {
            panic!("expected WriteFile, got {fx:?}");
        };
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
        let (stat_ed, fx) = write_file(ed.clone(), "b.txt", Vec::new());
        let [Effect::StatDisk { target, path }] = fx.as_slice() else {
            panic!("expected StatDisk, got {fx:?}");
        };
        let (ed, fx) = disk_inspected(
            stat_ed,
            *target,
            path.clone(),
            StatOutcome::Missing,
            Vec::new(),
        );
        let [Effect::WriteFile(request)] = fx.as_slice() else {
            panic!("expected WriteFile, got {fx:?}");
        };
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

    /// The `StatDisk` that `write_file` requests for `input`.
    fn stat_for_write(ed: Editor, input: &str) -> (Editor, StatTarget, FilePath) {
        let (ed, fx) = write_file(ed, input, Vec::new());
        let [Effect::StatDisk { target, path }] = fx.as_slice() else {
            panic!("expected StatDisk, got {fx:?}");
        };
        (ed, *target, path.clone())
    }

    #[test]
    fn write_file_to_existing_unvisited_file_asks() {
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf);
        let id = ed.window().buffer;
        let (ed, target, path) = stat_for_write(ed, "other.txt");
        assert_eq!(target, StatTarget::SaveAs(id));

        let (ed, fx) = disk_inspected(
            ed,
            target,
            path,
            StatOutcome::Present(checkpoint(9)),
            Vec::new(),
        );
        assert_eq!(fx, [] as [Effect; 0]);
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
        let (_, fx) = disk_inspected(ed, target, path, StatOutcome::Missing, Vec::new());
        assert!(
            matches!(fx.as_slice(), [Effect::WriteFile(request)] if request.path().as_str() == "other.txt")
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
        let (ed, fx) = disk_inspected(
            ed,
            target,
            path,
            StatOutcome::Present(checkpoint(9)),
            Vec::new(),
        );
        assert!(fx.is_empty());
        assert_eq!(ed.mode(), &Mode::normal());
    }

    #[test]
    fn confirming_old_binding_cannot_write_to_new_binding() {
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf);
        let (ed, target, path) = stat_for_write(ed, "f.txt");
        let (ed, fx) = disk_inspected(
            ed,
            target,
            path,
            StatOutcome::Present(checkpoint(9)),
            Vec::new(),
        );
        assert!(fx.is_empty());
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
        let (ed, fx) = disk_inspected(
            ed,
            StatTarget::Save(id),
            path.clone(),
            StatOutcome::Missing,
            Vec::new(),
        );
        let [Effect::WriteFile(request)] = fx.as_slice() else {
            panic!("expected an initial write");
        };
        let (ed, fx) = disk_inspected(
            ed,
            StatTarget::SaveAs(id),
            path.clone(),
            StatOutcome::Missing,
            Vec::new(),
        );
        assert!(fx.is_empty());

        let (ed, _) = step(
            ed,
            Event::Written {
                request: request.clone(),
                result: Err("write failed".into()),
            },
        );
        let (ed, fx) = disk_inspected(
            ed,
            StatTarget::Save(id),
            path,
            StatOutcome::Missing,
            Vec::new(),
        );
        let [Effect::WriteFile(retry)] = fx.as_slice() else {
            panic!("expected a retry after the failed write");
        };
        let revision = ed.buffer().write_revision();
        let (ed, _) = step(
            ed,
            Event::Written {
                request: request.clone(),
                result: Ok((checkpoint(3), revision)),
            },
        );
        assert!(ed.is_write_pending(retry));
        assert_eq!(ed.buffer().backing().disk(), DiskState::Missing);
    }

    #[test]
    fn late_own_file_save_cannot_undo_a_completed_save_as() {
        let ed = opened_missing_file();
        let id = ed.buffer().id();
        let old_path = FilePath::resolve("", "f.txt");
        let new_path = FilePath::resolve("", "other.txt");
        let revision = ed.buffer().write_revision();
        let (ed, fx) = disk_inspected(
            ed,
            StatTarget::Save(id),
            old_path,
            StatOutcome::Missing,
            Vec::new(),
        );
        let [Effect::WriteFile(old_request)] = fx.as_slice() else {
            panic!("expected own-file write");
        };
        let (ed, fx) = disk_inspected(
            ed,
            StatTarget::SaveAs(id),
            new_path.clone(),
            StatOutcome::Missing,
            Vec::new(),
        );
        let [Effect::WriteFile(new_request)] = fx.as_slice() else {
            panic!("expected save-as write");
        };
        let old_reply = Event::Written {
            request: old_request.clone(),
            result: Ok((checkpoint(3), revision.clone())),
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
        let (ed, _) = ed.begin_write(request.clone(), Vec::new());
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
            let (ed, _) = ed.begin_write(request.clone(), Vec::new());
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
        let (ed, _) = ed.begin_write(request.clone(), Vec::new());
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
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf);
        let (ed, applied) = ed.apply(Edit::insert(0, b"x"));
        assert!(applied.is_some());
        let id = ed.buffer().id();
        let before = ed.buffer().undo().groups()[0].edits().as_ptr();
        let request = WriteRequest::save(id, FilePath::resolve("", "f.txt"));
        let (ed, _) = ed.begin_write(request.clone(), Vec::new());
        let result = Ok((checkpoint(4), ed.buffer().write_revision()));
        let ed = ed.finish_write(request.clone(), result);
        assert!(!ed.is_write_pending(&request));
        assert!(!ed.buffer().modified());
        assert_eq!(ed.buffer().backing().disk(), known(4));
        assert_eq!(ed.buffer().undo().groups()[0].edits().as_ptr(), before);
    }

    #[test]
    fn save_reply_to_new_path_preserves_undo_storage() {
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
        let (ed, _) = ed.begin_write(request.clone(), Vec::new());
        let ed = ed.finish_write(request, result);
        assert_eq!(ed.buffer().name(), "other.txt");
        assert_eq!(ed.buffer().backing().resolved_path(), Some(&path));
        assert_eq!(ed.buffer().backing().disk(), known(4));
        assert!(!ed.buffer().modified());
        assert_eq!(ed.buffer().undo().groups()[0].edits().as_ptr(), before);
    }

    #[test]
    fn write_file_to_own_path_uses_save_check() {
        // The buffer's file is f.txt with recorded state Known(3).
        let ed = file_buffer(Editor::default(), b"abc", Eol::Lf).with_current_buffer(|b| {
            b.set_backing(Backing::File {
                path: FilePath::resolve("", "f.txt"),
                disk: known(3),
            })
        });
        let (ed, target, path) = stat_for_write(ed, "f.txt");

        // Unchanged on disk: written without asking.
        let (same, fx) = disk_inspected(
            ed.clone(),
            target,
            path.clone(),
            StatOutcome::Present(checkpoint(3)),
            Vec::new(),
        );
        assert!(matches!(fx.as_slice(), [Effect::WriteFile(_)]));
        assert!(matches!(same.mode(), Mode::Normal { .. }));

        // Changed on disk: the external-change question, not the overwrite one.
        let (changed, fx) = disk_inspected(
            ed,
            target,
            path,
            StatOutcome::Present(checkpoint(4)),
            Vec::new(),
        );
        assert_eq!(fx, [] as [Effect; 0]);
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
        let (ed, fx) = confirmed(ed, question, Vec::new());
        let [Effect::WriteFile(request)] = fx.as_slice() else {
            panic!("expected confirmed save-as write");
        };
        assert_eq!(request.id(), id);
        assert_eq!(request.source_path(), Some(&FilePath::resolve("", "f.txt")));
        assert_eq!(request.path(), &path);
        // Only `written` moves the buffer (I-36).
        assert_eq!(ed.buffer().name(), "f.txt");
    }

    #[test]
    fn save_of_missing_opened_file_asks_when_created_externally_and_writes_when_missing() {
        let ed = opened_missing_file();
        let id = ed.window().buffer;
        let (asked, fx) = disk_inspected(
            ed.clone(),
            StatTarget::Save(id),
            FilePath::resolve("", "f.txt"),
            StatOutcome::Present(checkpoint(5)),
            Vec::new(),
        );
        assert_eq!(fx, [] as [Effect; 0]);
        assert!(matches!(
            asked.mode(),
            Mode::Confirm {
                kind: Confirm::SaveExternal { .. },
                ..
            }
        ));

        let (_, fx) = disk_inspected(
            ed,
            StatTarget::Save(id),
            FilePath::resolve("", "f.txt"),
            StatOutcome::Missing,
            Vec::new(),
        );
        assert!(matches!(fx.as_slice(), [Effect::WriteFile(_)]));
    }

    #[test]
    fn confirmed_kill_modified_ignores_closed_buffer() {
        let (ed, id) = Editor::default().add_buffer("tmp", Doc::from_bytes(b"abc"), Backing::None);
        let ed = ed.with_buffer(id, Buffer::mark_modified).kill_buffer_id(id);
        let before = ed.buffer().clone();
        let (ed, fx) = confirmed(ed, Confirm::KillModified(id), Vec::new());
        assert!(fx.is_empty());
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
        let (ed, fx) = confirmed(ed, Confirm::RecoverFile { id, recovered }, Vec::new());
        assert!(fx.is_empty());
        assert_eq!(ed.buffer(), &before);
    }
}
