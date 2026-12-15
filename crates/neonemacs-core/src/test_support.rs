//! Helpers for unit tests inside the core. They drive `step` and never perform an effect: a
//! transition that asks the shell for anything panics, so such a test belongs in `tests/`,
//! where the shell performs the effects (I-10, I-11).

use crate::config::Config;
use crate::effect::{Effects, Event};
use crate::eol::Eol;
use crate::file::{Backing, DiskCheckpoint, DiskState, FilePath};
use crate::keymap::{Code, Key, parse_key};
use crate::{BufferId, Doc, Editor, dispatch, doc_range_bytes, encode_doc_eol, step};
use neonemacs_syntax::SyntaxDef;
use alloc::borrow::ToOwned;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

fn no_effects(ed: Editor, fx: &Effects) -> Editor {
    assert!(fx.is_empty(), "effect needs shell: {fx:?}");
    ed
}

/// Handles a key.
///
/// # Panics
///
/// Panics if the key causes an effect.
#[must_use]
pub fn press(ed: Editor, key: Key) -> Editor {
    let (ed, fx) = step(ed, Event::Key(key));
    no_effects(ed, &fx)
}

/// Presses each whitespace-separated key token of `s`, in `parse_key` notation such as `C-x C-s`.
///
/// # Panics
///
/// Panics if `s` contains an invalid key notation or a key causes an effect.
#[must_use]
pub fn keys(mut ed: Editor, s: &str) -> Editor {
    for token in s.split_whitespace() {
        ed = press(ed, parse_key(token).unwrap());
    }
    ed
}

/// Types `s` as plain characters. A newline is RET.
///
/// # Panics
///
/// Panics if a key causes an effect.
#[must_use]
pub fn typ(mut ed: Editor, s: &str) -> Editor {
    for c in s.chars() {
        let code = if c == '\n' {
            Code::Enter
        } else {
            Code::Char(c)
        };
        ed = press(ed, Key::plain(code));
    }
    ed
}

/// Sets the mark at point the way a user without a key for it does: `M-x set-mark-command RET`.
#[must_use]
pub fn set_mark(ed: Editor) -> Editor {
    keys(typ(keys(ed, "M-x"), "set-mark-command"), "RET")
}

/// Runs a command.
///
/// # Panics
///
/// Panics if the command causes an effect.
pub fn run_command(ed: Editor, run: impl FnOnce(Editor, Effects) -> (Editor, Effects)) -> Editor {
    let (ed, fx) = dispatch::command(ed, |ed| run(ed, Vec::new()));
    no_effects(ed, &fx)
}

/// The text of the selected buffer.
#[must_use]
pub fn text(ed: &Editor) -> String {
    let doc = ed.buffer().text();
    let bytes = doc_range_bytes(doc, 0..doc.total_bytes());
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Creates a default editor whose current buffer holds `s`.
#[must_use]
pub fn editor_with(s: &str) -> Editor {
    Editor::new(Config::default())
        .with_current_buffer(|b| b.with_text(Doc::from_bytes(s.as_bytes())))
}

/// Replaces the selected buffer with an unmodified file-backed buffer holding `bytes`.
pub fn file_buffer(mut ed: Editor, bytes: &[u8], eol: Eol) -> Editor {
    let from = ed.buffer().eol();
    if from != eol {
        let (next, applied) = ed.apply(crate::Edit::SetEol { from, to: eol });
        assert!(applied.is_some());
        ed = next;
    }
    ed.with_current_buffer(|b| {
        b.with_text(Doc::from_bytes(bytes))
            .set_name("f.txt")
            .set_backing(Backing::File {
                path: FilePath::resolve("", "f.txt"),
                disk: DiskState::Unknown,
            })
            .mark_clean()
    })
}

/// Encodes buffer `id` without the shell's save validation or file I/O.
pub fn encoded_bytes(ed: &Editor, id: BufferId) -> Vec<u8> {
    let buf = ed.buffer_by_id(id);
    assert!(buf.file_path().is_some());
    let doc = buf.text();
    let mut out = Vec::with_capacity(doc.total_bytes());
    let Ok(()) = encode_doc_eol::<core::convert::Infallible>(doc, buf.eol(), |chunk| {
        out.extend_from_slice(chunk);
        Ok(())
    });
    out
}

/// Builds a minimal [`SyntaxDef`] for tests with only `name` and one `ext` populated.
#[must_use]
pub fn dummy_syntax(name: &str, ext: &str) -> SyntaxDef {
    SyntaxDef::new(
        name,
        vec![ext.to_owned()],
        Vec::new(),
        None,
        Vec::new(),
        Vec::new(),
        false,
    )
}

/// Builds a [`DiskCheckpoint`] with zero mtime and `size` bytes.
#[must_use]
pub fn checkpoint(size: u64) -> DiskCheckpoint {
    DiskCheckpoint {
        mtime: core::time::Duration::ZERO,
        size,
    }
}
