//! Opening and reading files: asking the shell to read and applying what it read (new buffer or
//! revert) (docs/context.md §3.2, §4.2).

use crate::buffer::{Buffer, BufferId};
use crate::commands::basic::switch_to;
use crate::editor::{Confirm, Editor};
use crate::effect::{Effect, Effects, ReadTarget, RecoveredFile};
use crate::file::{Backing, DiskState, FilePath, ReadOutcome};
use crate::{Doc, goto_line_offset};
use alloc::format;
use alloc::string::String;

/// Reuses an existing buffer or asks the shell to read a resolved `path` for a new one.
/// `line` sets the starting point only for a new buffer; `show` selects either buffer.
#[must_use]
pub fn request_open(
    ed: Editor,
    path: FilePath,
    line: Option<usize>,
    show: bool,
    mut fx: Effects,
) -> (Editor, Effects) {
    if let Some(id) = ed.buffers().find_by_path(path.as_str()).map(Buffer::id) {
        return (if show { switch_to(ed, id) } else { ed }, fx);
    }
    fx.push(Effect::ReadFile {
        target: ReadTarget::Open { line, show },
        path,
        max_size: ed.config().max_file_size(),
    });
    (ed, fx)
}

/// Opens the file `input` in a new buffer, or shows it if it is already open.
pub fn find_file(ed: Editor, input: &str, fx: Effects) -> (Editor, Effects) {
    if input.is_empty() {
        return (ed, fx);
    }
    let path = ed.resolve_path(input);
    request_open(ed, path, None, true, fx)
}

pub fn revert_buffer(ed: Editor) -> (Editor, Option<Effect>) {
    let id = ed.window().buffer;
    if ed.buffer().file_path().is_none() {
        return (ed.set_message("Buffer has no file to revert to"), None);
    }
    if ed.buffer().modified() {
        let ed = ed.confirm(
            Confirm::RevertModified(id),
            "Discard changes and revert? (y or n)",
        );
        (ed, None)
    } else {
        revert_now(ed, id)
    }
}

/// Asks the shell to read the file again. The result comes back as `FileRead` (C-12).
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

/// Applies the result of a file read: a new buffer for `Open`, a reload for `Revert` (C-11, C-12).
/// A file over `max-file-size` is refused: `Open` makes no buffer, `Revert` keeps the buffer
/// unchanged (I-04). Only a new buffer triggers a recovery probe.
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
        // A read response can arrive after another open of the same path (I-37).
        return (if show { switch_to(ed, id) } else { ed }, None);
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
                let pos = goto_line_offset(ed.buffer_by_id(id).text(), n);
                ed = ed.with_buffer(id, |b| b.set_saved_point(pos));
            }
            if show {
                ed = switch_to(ed, id);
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

#[cfg(test)]
mod tests {
    use alloc::borrow::ToOwned;
    use alloc::vec::Vec;

    use super::*;
    use crate::config::{Config, Setting, Value};
    use crate::eol::{Eol, EolStreamDecoder};
    use crate::file::DiskCheckpoint;
    use crate::test_support::{encoded_bytes, file_buffer, typ};
    use crate::{Event, Mode, step};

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

    /// An editor whose `max-file-size` is 4 bytes.
    fn small_limit() -> Editor {
        Editor::new(
            Config::default()
                .set(Setting::MaxFileSize, Value::Int(4))
                .unwrap(),
        )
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
        let (ed, fx) = apply_read(
            ed,
            ReadTarget::Revert(id),
            path,
            Ok(loaded(None, b"new\n")),
        );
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
        let ed = small_limit();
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
        let ed =
            file_buffer(small_limit(), b"ab", Eol::Lf).with_current_buffer(Buffer::mark_modified);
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
        let (ed, fx) = request_open(ed, path.clone(), Some(2), false, Vec::new());
        assert_eq!(fx, [] as [Effect; 0]);
        assert_eq!(ed.buffer().saved_point(), 0);

        let (ed, fx) = find_file(ed, "../w/a.txt", Vec::new());
        assert_eq!(ed.buffers().len(), count);
        assert_eq!(fx, [] as [Effect; 0]);

        for result in [
            Err("read failed".to_owned()),
            Ok(loaded(None, b"late")),
        ] {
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
    fn find_file_requests_the_resolved_path() {
        let ed = Editor::default().with_cwd("/w".to_owned());
        let max_size = ed.config().max_file_size();
        let (_, fx) = find_file(ed, "sub/../new.txt", Vec::new());
        assert_eq!(
            fx,
            [Effect::ReadFile {
                target: ReadTarget::Open {
                    line: None,
                    show: true
                },
                path: FilePath::resolve("", "/w/new.txt"),
                max_size,
            }],
        );
    }

    #[test]
    fn read_response_uses_the_requested_path_without_resolving_again() {
        let ed = Editor::default().with_cwd("project".to_owned());
        let (ed, fx) = find_file(ed, "note.txt", Vec::new());
        let [Effect::ReadFile { target, path, .. }] = fx.as_slice() else {
            panic!("expected a file read");
        };
        assert_eq!(path.as_str(), "project/note.txt");
        let (ed, fx) = apply_read(ed, *target, path.clone(), Ok(ReadOutcome::Missing));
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

        // C-g cancels without deleting .rec and keeps disk content.
        let (ed_cancel, fx_cancel) = step(ed.clone(), Event::Key(Key::ctrl('g')));
        assert_eq!(*ed_cancel.buffer().text(), Doc::from_bytes(b"disk"));
        assert!(!ed_cancel.buffer().modified());
        assert_eq!(fx_cancel, [] as [Effect; 0]);

        // 'n' declines and deletes .rec while keeping disk content.
        let (ed_no, fx_no) = step(ed.clone(), Event::Key(Key::plain(Code::Char('n'))));
        assert_eq!(*ed_no.buffer().text(), Doc::from_bytes(b"disk"));
        assert!(!ed_no.buffer().modified());
        assert_eq!(fx_no, [Effect::DeleteRecovery(cleanup.clone())]);

        // 'y' restores doc & eol, marks modified, preserves disk Backing, and deletes .rec.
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

    #[test]
    fn revert_buffer_on_modified_unbacked_buffer_does_not_confirm() {
        let ed = typ(Editor::default(), "unsaved scratch text");
        assert!(ed.buffer().modified());
        assert!(ed.buffer().file_path().is_none());
        let (ed, effect) = revert_buffer(ed);
        assert_eq!(ed.mode(), &Mode::normal());
        assert_eq!(ed.message(), "Buffer has no file to revert to");
        assert_eq!(effect, None);
    }
}
