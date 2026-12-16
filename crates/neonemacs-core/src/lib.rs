//! Pure editor transitions. Nothing here touches the file system, a process, Lua, or the terminal (I-10).

#![forbid(unsafe_code)]
#![no_std]

extern crate alloc;

use alloc::vec::Vec;
use core::ops::ControlFlow;

mod buffer;
mod commands;
mod config;
mod dispatch;
mod editor;
pub mod effect;
mod eol;
mod file;
mod keymap;
mod persistence;
pub mod render;
#[cfg(test)]
mod scenarios;
mod search;
#[cfg(test)]
pub(crate) mod test_support;
mod undo;
pub mod width;
mod window;

pub use buffer::{Buffer, BufferId, BufferRevision};
pub use commands::{is_builtin, record_init_error, word_range};
pub use config::{Config, Setting, ShellSpec, Value};
pub use editor::{CANCEL_MESSAGE, Confirm, Editor, LastCommand, MatchKind, Mode, Prompt, Purpose};
pub use eol::{Eol, EolStreamDecoder, encode_doc_eol};
pub use file::{Backing, DiskCheckpoint, DiskState, FilePath, ReadOutcome};
pub use keymap::{
    AliasTarget, Code, Key, KeySeq, Prefix, parse_key, parse_key_seq, parse_single_char,
};
pub use persistence::request_open;
pub use undo::Edit;
pub(crate) use weave_tree::CHUNK_CAP;
pub use weave_tree::{DocError, MAX_SLICE_BYTES, Unit};
pub use window::{Dir, Window};

pub type Doc = weave_tree::WeaveTree;
pub type DocBuilder = weave_tree::WeaveTreeBuilder;
pub type Replace = weave_tree::Replace;

#[must_use]
pub fn unit_char(unit: Unit) -> char {
    match unit {
        Unit::Char(c) => c,
        Unit::Raw(b) => char::from(b),
    }
}

/// 0-based line index containing `pos` (clamped and floored to a `Unit` boundary).
///
/// # Panics
///
/// Panics only if internal `Doc` line-offset invariants are violated.
#[must_use]
pub fn line_at(doc: &Doc, pos: usize) -> usize {
    let p = doc.floor_boundary(pos.min(doc.total_bytes()));
    doc.offset_to_line(p).expect("floor_boundary is valid")
}

/// Starting byte offset of the line containing `pos` (clamped and floored to a `Unit` boundary).
///
/// # Panics
///
/// Panics only if internal `Doc` line-offset invariants are violated.
#[must_use]
pub fn line_start(doc: &Doc, pos: usize) -> usize {
    doc.line_to_offset(line_at(doc, pos))
        .expect("line < total_lines")
}

/// Ending byte offset (excluding `'\n'`) of the line containing `pos`.
///
/// # Panics
///
/// Panics only if internal `Doc` line-offset invariants are violated.
#[must_use]
pub fn line_end(doc: &Doc, pos: usize) -> usize {
    let total = doc.total_bytes();
    let line = line_at(doc, pos);
    if line + 1 < doc.total_lines() {
        doc.line_to_offset(line + 1)
            .expect("line + 1 < total_lines")
            - 1
    } else {
        total
    }
}

/// Starting byte offset of 1-based `one_based_line`, clamped to `[1, doc.total_lines()]`.
#[must_use]
pub(crate) fn goto_line_offset(doc: &Doc, one_based_line: usize) -> usize {
    let line_idx = one_based_line.saturating_sub(1).min(doc.total_lines() - 1);
    doc.line_to_offset(line_idx).expect("line < total_lines")
}

/// Streams all bytes of `range` from `doc` into a `Vec<u8>`.
#[must_use]
pub fn doc_range_bytes(doc: &Doc, range: core::ops::Range<usize>) -> Vec<u8> {
    let total = doc.total_bytes();
    let start = range.start.min(total);
    let end = range.end.min(total);
    if start >= end {
        return Vec::new();
    }
    let mut offset = doc.floor_boundary(start);
    let mut bytes = Vec::with_capacity(end - start);
    let _ = doc.try_for_each_slice(offset..doc.ceil_boundary(end), |chunk| {
        let lo = start.saturating_sub(offset);
        let hi = (end - offset).min(chunk.len());
        bytes.extend_from_slice(&chunk[lo..hi]);
        offset += chunk.len();
        ControlFlow::<()>::Continue(())
    });
    bytes
}

/// Copies at most one small chunk rather than pinning larger backing allocations.
#[must_use]
pub(crate) fn compact_small(doc: Doc) -> Doc {
    let len = doc.total_bytes();
    if len > CHUNK_CAP || doc.backing_bytes() <= CHUNK_CAP {
        return doc;
    }
    let bytes = doc_range_bytes(&doc, 0..len);
    Doc::from_bytes(&bytes)
}

use crate::effect::{Effects, Event};

/// Applies `event` to the editor. Returns the new editor and the effects the shell must perform.
#[must_use]
pub fn step(ed: Editor, event: Event) -> (Editor, Effects) {
    match event {
        Event::Key(key) => {
            let (ed, effect) = dispatch::handle_key(ed, key);
            (ed, effect.into_iter().collect())
        }
        Event::Run(name) => dispatch::run_named(ed, &name, Vec::new()),
        Event::Disk {
            target,
            path,
            outcome,
        } => {
            let (ed, effect) = persistence::disk_inspected(ed, target, path, outcome);
            (ed, effect.into_iter().collect())
        }
        Event::Written { request, result } => (ed.finish_write(request, result), Vec::new()),
        Event::FileRead {
            target,
            path,
            result,
        } => {
            let (ed, effect) = persistence::file_read(ed, target, path, result);
            (ed, effect.into_iter().collect())
        }
        Event::RecoveryProbed { id, result } => {
            (persistence::recovery_probed(ed, id, result), Vec::new())
        }
        Event::RecoveryCleanupFailed(error) => (ed.append_message(error), Vec::new()),
        Event::ShellDone(result) => (commands::shell_done(ed, result), Vec::new()),
        Event::LuaDone(result) => (commands::lua_done(ed, result), Vec::new()),
        Event::InitLoaded(load) => (commands::init_loaded(ed, load), Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::config::Config;
    use crate::effect::{Effect, Event};
    use crate::keymap::{Code, Key};

    #[test]
    fn step_returns_editor_and_effects() {
        let ed = Editor::new(Config::default());
        let (ed, fx) = step(ed, Event::Key(Key::plain(Code::Char('a'))));
        assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"a"));
        assert_eq!(fx, [] as [Effect; 0]);
    }
}
