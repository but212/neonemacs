//! File operations: user commands for opening, reverting, saving, quitting with unsaved buffers,
//! and EOL toggling (docs/context.md §3.1, §3.2, §4.2). Host persistence and read/recovery
//! protocols live in `crate::persistence`.

use crate::buffer::Buffer;
use crate::editor::{Confirm, Editor};
use crate::effect::{Effect, StatTarget};
use crate::persistence::{destination_conflict, request_open, revert_now};
use crate::undo::Edit;
use alloc::format;
use alloc::vec::Vec;
use core::fmt::Write;

/// Opens the file `input` in a new buffer, or shows it if it is already open.
pub fn find_file(ed: Editor, input: &str) -> (Editor, Option<Effect>) {
    if input.is_empty() {
        return (ed, None);
    }
    let path = ed.resolve_path(input);
    request_open(ed, path, None, true)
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

/// Saves the current buffer. A file-backed buffer asks the shell for its disk state first
/// (`StatDisk`); `disk_inspected` then applies the external-change check (I-03).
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

/// Writes the current buffer to a new file name, binding it only upon success.
pub fn write_file(ed: Editor, input: &str) -> (Editor, Option<Effect>) {
    if input.is_empty() {
        return (ed, None);
    }
    let id = ed.window().buffer;
    let path = ed.resolve_path(input);
    if let Some(message) = destination_conflict(&ed, id, &path) {
        return (ed.set_message(message), None);
    }
    (
        ed,
        Some(Effect::StatDisk {
            target: StatTarget::SaveAs(id),
            path,
        }),
    )
}

/// Switches the buffer between LF and CRLF as an undoable edit (I-20). `apply` refuses a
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
    use alloc::string::String;

    use super::*;
    use crate::Doc;
    use crate::eol::Eol;
    use crate::file::{Backing, DiskState, FilePath};
    use crate::test_support::{encoded_bytes, file_buffer};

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
            let (ed, effect) = write_file(ed.clone(), path);
            assert_eq!(effect, None);
            assert_eq!(ed.message(), "Buffer g.txt is visiting g.txt");
            assert_eq!(*ed.buffer().backing(), before);
        }
    }

    #[test]
    fn find_file_requests_the_resolved_path() {
        use crate::effect::ReadTarget;

        let ed = Editor::default().with_cwd("/w".to_owned());
        let max_size = ed.config().max_file_size();
        let (_, effect) = find_file(ed, "sub/../new.txt");
        assert_eq!(
            effect,
            Some(Effect::ReadFile {
                target: ReadTarget::Open {
                    line: None,
                    show: true
                },
                path: FilePath::resolve("", "/w/new.txt"),
                max_size,
            }),
        );
    }

    #[test]
    fn revert_buffer_on_modified_unbacked_buffer_does_not_confirm() {
        use crate::Mode;
        use crate::test_support::typ;

        let ed = typ(Editor::default(), "unsaved scratch text");
        assert!(ed.buffer().modified());
        assert!(ed.buffer().file_path().is_none());
        let (ed, effect) = revert_buffer(ed);
        assert_eq!(ed.mode(), &Mode::normal());
        assert_eq!(ed.message(), "Buffer has no file to revert to");
        assert_eq!(effect, None);
    }
}
