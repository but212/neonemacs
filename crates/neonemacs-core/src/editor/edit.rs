//! The edit pipeline (§7, I-01, I-06, I-09, I-38). `apply` is the single edit point: every change
//! to a buffer goes through it, so the read-only check, undo, and anchor moves stay in one place.

use super::{Buffer, Editor, LastCommand, Window};
use crate::effect::Effects;
use crate::undo::{Edit, RecordedEdit};
use crate::width::{column, unit_width};
use crate::{BufferId, Doc, Unit};
use alloc::vec::Vec;

impl Editor {
    /// Applies `edit` to the buffer of the selected window. Returns the new editor and
    /// the number of undo groups dropped to respect the limit, or `None` when refused.
    #[must_use]
    pub fn apply(self, edit: Edit) -> (Self, Option<usize>) {
        self.apply_recorded(edit.into())
    }

    fn apply_recorded(mut self, edit: RecordedEdit) -> (Self, Option<usize>) {
        let id = self.window().buffer;
        if self.buffer_by_id(id).view_only() {
            return (self.set_message("Buffer is read-only"), None);
        }

        let span = edit.span;
        let mut dropped_res = None;
        let undo_limit = self.settings.config.undo_limit();
        self.buffers = self.buffers.update_trusted(id, |buf| {
            let (buf, dropped) = buf.apply_recorded(edit, undo_limit);
            dropped_res = dropped;
            buf
        });
        if dropped_res.is_none() {
            return (self, None);
        }

        // The yank offsets describe the text before this edit, so the yank ends here (I-38).
        if matches!(self.last, LastCommand::Yank { .. }) {
            self.last = LastCommand::Other;
        }

        let text = self.buffers.get_by_id(id).text();
        let anchor = |a| text.floor_boundary(span.remap(a));
        self.windows = self.windows.map_windows(&|w| {
            if w.buffer == id {
                Window {
                    point: anchor(w.point),
                    top: anchor(w.top),
                    ..w
                }
            } else {
                w
            }
        });

        (self, dropped_res)
    }

    /// Replaces `start..end` with `bytes` in a single atomic undo step.
    /// Returns the updated editor and `true` if the edit was applied (or was a no-op).
    #[must_use]
    pub fn replace_range(self, start: usize, end: usize, bytes: &[u8]) -> (Self, bool) {
        let text = self.buffer().text();
        let start = text.floor_boundary(start);
        let end = text.ceil_boundary(end);
        let delete_len = end.saturating_sub(start);
        if delete_len == 0 && bytes.is_empty() {
            return (self, true);
        }
        let insert = Doc::from_bytes(bytes);
        let (ed, applied) = self.apply(Edit::replace(start, delete_len, insert));
        (ed, applied.is_some())
    }

    /// Deletes `start..end` without returning a copy of the removed bytes.
    #[must_use]
    pub fn delete_only(self, start: usize, end: usize) -> Self {
        self.replace_range(start, end, b"").0
    }

    /// Deletes `start..end` and pushes the removed `Doc` slice to the kill ring.
    /// Consecutive kills append to one entry (I-09).
    #[must_use]
    pub fn kill_range(self, start: usize, end: usize) -> Self {
        let text = self.buffer().text();
        let start = text.floor_boundary(start);
        let end = text.ceil_boundary(end);
        if start >= end {
            return self;
        }
        let Ok(killed) = text.slice(start..end) else {
            return self;
        };
        let (ed, applied) = self.apply(Edit::delete(start, end - start));
        if applied.is_none() || killed.total_bytes() == 0 {
            return ed;
        }
        let max = ed.config().kill_ring_max();
        let ed = if ed.prev == LastCommand::Kill || ed.last == LastCommand::Kill {
            ed.with_kill_ring(|kr| kr.append_last(killed))
        } else {
            ed.with_kill_ring(|kr| kr.push(killed, max))
        };
        ed.set_last(LastCommand::Kill)
    }

    /// Inserts `bytes` at `pos` and moves point after them.
    #[must_use]
    pub fn insert_at(self, pos: usize, bytes: &[u8]) -> Self {
        let pos = self.buffer().text().floor_boundary(pos);
        let (ed, applied) = self.apply(Edit::insert(pos, bytes));
        if applied.is_some() {
            ed.move_point(pos + bytes.len())
        } else {
            ed
        }
    }

    /// Ends the current undo group.
    #[must_use]
    pub fn boundary(self) -> Self {
        self.close_undo_group().0
    }

    fn close_undo_group(mut self) -> (Self, usize) {
        let id = self.window().buffer;
        let limit = self.settings.config.undo_limit();
        let old_groups = self.buffer().undo().groups().len();
        self.buffers = self.buffers.update_trusted(id, |b| b.close_undo(limit));
        let groups = self.buffer().undo().groups().len();
        let dropped = old_groups - groups;
        if dropped > 0 {
            self.rebase_undo_chain(dropped, groups);
        }
        (self, dropped)
    }

    pub(super) fn rebase_undo_chain(&mut self, dropped: usize, groups: usize) {
        let rebase = |command| match command {
            LastCommand::Undo { next, redo_count } => LastCommand::Undo {
                next: next.saturating_sub(dropped),
                redo_count: redo_count.min(groups),
            },
            LastCommand::Redo { next, remaining } => {
                let (next, remaining) = next
                    .checked_sub(dropped)
                    .map_or((0, 0), |i| (i, remaining.min(i + 1)));
                LastCommand::Redo { next, remaining }
            }
            other => other,
        };
        self.last = rebase(self.last);
        self.prev = rebase(self.prev);
    }

    pub(super) fn clear_undo_chain(&mut self) {
        for command in [&mut self.last, &mut self.prev] {
            if matches!(command, LastCommand::Undo { .. } | LastCommand::Redo { .. }) {
                *command = LastCommand::Other;
            }
        }
    }

    #[must_use]
    pub const fn begin_command(mut self) -> Self {
        self.prev = self.last;
        self.last = LastCommand::Other;
        self
    }

    /// Closes the undo group after a command, unless the command was an insert.
    #[must_use]
    pub fn end_command(self) -> Self {
        if matches!(self.last, LastCommand::Insert { .. }) {
            self
        } else {
            self.boundary()
        }
    }

    /// Inserts a typed character at point. Up to `amalgamating-undo-limit` characters share an undo group.
    #[must_use]
    pub fn self_insert(mut self, c: char) -> Self {
        let count = match self.prev {
            LastCommand::Insert { count }
                if count < self.settings.config.amalgamating_undo_limit() =>
            {
                count + 1
            }
            _ => {
                self = self.boundary();
                1
            }
        };
        let at = self.buffer().text().floor_boundary(self.window().point);
        let (ed, applied, len) = if c == '\t' && self.settings.config.expand_tabs() {
            let m = self.settings.config.metrics();
            let col = column(self.buffer().text(), at, m);
            let spaces = unit_width(Unit::Char('\t'), col, m);
            let bytes = alloc::vec![b' '; spaces];
            let (ed, applied) = self.apply(Edit::insert(at, bytes));
            (ed, applied, spaces)
        } else {
            let mut utf8 = [0u8; 4];
            let s = c.encode_utf8(&mut utf8);
            let len = s.len();
            let (ed, applied) = self.apply(Edit::insert(at, s.as_bytes()));
            (ed, applied, len)
        };
        if applied.is_none() {
            return ed;
        }
        let mut ed = ed.with_window(|w| Window {
            point: at + len,
            ..w
        });
        ed.last = LastCommand::Insert { count };
        ed
    }

    fn apply_undo_group(mut self, id: BufferId, idx: usize) -> (Self, Option<usize>) {
        let (clean_epoch, inverses) = {
            let group = &self.buffer_by_id(id).undo().groups()[idx];
            let inverses: Vec<RecordedEdit> = group.edits().iter().rev().cloned().collect();
            (group.clean_epoch(), inverses)
        };
        let mut dropped = 0;
        let mut complete = true;
        for inv in inverses {
            let (next, applied) = self.apply_recorded(inv);
            self = next;
            if let Some(d) = applied {
                dropped += d;
            } else {
                complete = false;
                break;
            }
        }
        if dropped > 0 {
            self.rebase_undo_chain(dropped, self.buffer().undo().groups().len());
        }
        let (mut ed, closed_dropped) = self.close_undo_group();
        // The group opened on text equal to the saved one, so undoing all of it restores that text (I-41).
        if complete && clean_epoch == Some(ed.buffer_by_id(id).epoch()) {
            ed.buffers = ed.buffers.update_trusted(id, Buffer::restore_clean);
        }
        (ed, complete.then_some(dropped + closed_dropped))
    }

    /// Keeps an active undo/redo chain alive when `undo` or `redo` cannot advance.
    const fn preserve_undo_chain(mut self) -> Self {
        if matches!(
            self.prev,
            LastCommand::Undo { .. } | LastCommand::Redo { .. }
        ) {
            self.last = self.prev;
        }
        self
    }

    /// Compatibility adapter: undo without changing the caller's pending effects.
    /// Use [`crate::step`] to run `undo` with the full command lifecycle.
    #[must_use]
    pub fn undo(self, fx: Effects) -> (Self, Effects) {
        (self.undo_command(), fx)
    }

    /// Emacs-style undo. Consecutive undos walk back through the log; any other
    /// command starts the next undo from the newest group, which undoes the last undo.
    #[must_use]
    pub(crate) fn undo_command(self) -> Self {
        let ed = self.boundary();
        let id = ed.window().buffer;
        let groups = ed.buffer_by_id(id).undo().groups().len();
        let (idx, prev_redo) = match ed.prev {
            LastCommand::Undo { next, redo_count } => {
                (next.checked_sub(1).filter(|&i| i < groups), redo_count)
            }
            _ => (groups.checked_sub(1), 0),
        };
        let Some(idx) = idx else {
            return ed
                .set_message("No further undo information")
                .preserve_undo_chain();
        };
        let (ed, dropped) = ed.apply_undo_group(id, idx);
        let Some(dropped) = dropped else {
            return ed.preserve_undo_chain();
        };
        let mut ed = ed;
        let len = ed.buffer_by_id(id).undo().groups().len();
        ed.last = LastCommand::Undo {
            next: idx.saturating_sub(dropped),
            redo_count: (prev_redo + 1).min(len),
        };
        ed
    }

    /// Compatibility adapter: redo without changing the caller's pending effects.
    /// Use [`crate::step`] to run `redo` with the full command lifecycle.
    #[must_use]
    pub fn redo(self, fx: Effects) -> (Self, Effects) {
        (self.redo_command(), fx)
    }

    /// Redoes undone groups from an active undo/redo chain without breaking it.
    #[must_use]
    pub(crate) fn redo_command(self) -> Self {
        let ed = self.boundary();
        let id = ed.window().buffer;
        let groups = ed.buffer_by_id(id).undo().groups().len();
        let target = match ed.prev {
            LastCommand::Undo { redo_count, .. } if redo_count > 0 => {
                groups.checked_sub(1).map(|t| (t, redo_count))
            }
            LastCommand::Redo { next, remaining } if remaining > 0 && next < groups => {
                Some((next, remaining))
            }
            _ => None,
        };
        let Some((target, prev_rem)) = target else {
            return ed
                .set_message("No further redo information")
                .preserve_undo_chain();
        };
        let (ed, dropped) = ed.apply_undo_group(id, target);
        let Some(dropped) = dropped else {
            return ed.preserve_undo_chain();
        };
        let mut ed = ed;
        let (next, remaining) = target
            .checked_sub(1 + dropped)
            .map_or((0, 0), |next| (next, (prev_rem - 1).min(next + 1)));
        ed.last = LastCommand::Redo { next, remaining };
        ed
    }
}

#[cfg(test)]
mod tests {
    use alloc::borrow::ToOwned;
    use alloc::format;
    use alloc::vec;

    use super::*;
    use crate::Backing;
    use crate::DiskCheckpoint;
    use crate::config::Config;
    use crate::dispatch::command;
    use crate::effect::Effect;
    use crate::effect::Event;
    use crate::effect::Event::ShellDone;
    use crate::keymap::{Code, Key};
    use crate::step;
    use crate::switch_to;
    use crate::test_support::keys;
    use crate::test_support::typ;
    use crate::test_support::{editor_with, press, run_command, text};

    fn type_char(ed: Editor, c: char) -> Editor {
        run_command(ed, |e, fx| (e.self_insert(c), fx))
    }

    fn undo(ed: Editor) -> Editor {
        run_command(ed, Editor::undo)
    }

    #[test]
    fn insert_at_and_kill_range_snap_to_unit_boundaries() {
        // "가" is 3 bytes: 0..3
        let ed = editor_with("가");
        assert_eq!(ed.buffer().text().total_bytes(), 3);

        // insert_at pos 1 (mid-character) should snap to boundary (0)
        let ed_ins = ed.clone().insert_at(1, b"a");
        assert_eq!(text(&ed_ins), "a가");

        // kill_range 1..2 should snap boundaries (0..3)
        let ed_del = ed.kill_range(1, 2);
        assert_eq!(text(&ed_del), "");
        assert_eq!(
            ed_del.kill_ring().last(),
            Some(&Doc::from_bytes("가".as_bytes()))
        );

        // insert_at on view_only buffer must NOT move point (I-06)
        let ed_ro = editor_with("hello").with_current_buffer(|b| b.set_view_only(true));
        let ed_ro = ed_ro.insert_at(0, b"x");
        assert_eq!(ed_ro.window().point, 0);
        assert_eq!(text(&ed_ro), "hello");
    }

    #[test]
    fn non_insert_command_closes_typing_undo_group() {
        // Typing 'hello', then DEL, then undo should restore 'hello'
        let ed = editor_with("");
        let ed = press(ed, Key::plain(Code::Char('h')));
        let ed = press(ed, Key::plain(Code::Char('e')));
        let ed = press(ed, Key::plain(Code::Char('l')));
        let ed = press(ed, Key::plain(Code::Char('l')));
        let ed = press(ed, Key::plain(Code::Char('o')));
        assert_eq!(text(&ed), "hello");

        let ed = press(ed, Key::plain(Code::Backspace));
        assert_eq!(text(&ed), "hell");

        // Undo should undo only DEL (restoring 'hello')
        let ed = press(ed, Key::ctrl('/'));
        assert_eq!(text(&ed), "hello");
    }

    #[test]
    fn undo_groups() {
        let ed = editor_with("");
        let ed = type_char(ed, 'a');
        let ed = type_char(ed, 'b');
        let ed = type_char(ed, 'c');
        assert_eq!(text(&ed), "abc");
        let ed = undo(ed);
        assert_eq!(text(&ed), "");
    }

    #[test]
    fn undo_chains_walk_back_and_non_undo_breaks_chain() {
        let base = editor_with("");
        let base = type_char(base, 'a');
        let base = run_command(base, |e, fx| (e, fx));
        let base = type_char(base, 'b');
        let base = run_command(base, |e, fx| (e, fx));
        let after_first = undo(base);
        assert_eq!(text(&after_first), "a");

        // Consecutive undo walks further back.
        assert_eq!(text(&undo(after_first.clone())), "");

        // An intervening command breaks the undo chain, so the next undo redoes.
        let broken = run_command(after_first, |e, fx| (e, fx));
        assert_eq!(text(&undo(broken)), "ab");
    }

    #[test]
    fn remap_replace_equals_delete_then_insert() {
        for pos in 0..6 {
            for removed in [0, 1, 3] {
                for inserted in [0, 1, 4] {
                    let replace =
                        Edit::replace(pos, removed, Doc::from_bytes(&vec![b'i'; inserted]));
                    let del = Edit::delete(pos, removed);
                    let ins = Edit::insert(pos, vec![b'i'; inserted]);
                    for a in 0..14 {
                        let remap = |edit: &Edit, x| RecordedEdit::from(edit.clone()).span.remap(x);
                        assert_eq!(
                            remap(&replace, a),
                            remap(&ins, remap(&del, a)),
                            "pos={pos} removed={removed} inserted={inserted} a={a}"
                        );
                    }
                }
            }
        }
    }

    fn checkpoint(size: u64) -> DiskCheckpoint {
        DiskCheckpoint {
            mtime: core::time::Duration::ZERO,
            size,
        }
    }

    /// A file-backed buffer that was just saved with `saved` as its text.
    fn saved(saved: &str) -> Editor {
        use crate::file::{Backing, DiskState, FilePath};
        Editor::new(Config::default()).with_current_buffer(|b| {
            b.with_text(Doc::from_bytes(saved.as_bytes()))
                .set_backing(Backing::File {
                    path: FilePath::resolve("", "f.txt"),
                    disk: DiskState::Unknown,
                })
                .record_saved(checkpoint(saved.len() as u64), 1 << 20)
        })
    }

    fn undo_fx(ed: Editor) -> (Editor, Effects) {
        command(ed, |ed| ed.undo(Vec::new()))
    }

    #[test]
    fn undoing_an_undo_returns_to_clean_through_the_original_group() {
        let ed = type_char(saved(""), 'a');
        assert!(ed.buffer().modified());
        let (ed, fx) = undo_fx(ed);
        assert_eq!(fx, [] as [Effect; 0]);
        assert!(!ed.buffer().modified());
        // A command in between breaks the undo chain, so this undo redoes "a".
        let ed = run_command(ed, |e, fx| (e.move_point(0), fx));
        let (ed, fx) = undo_fx(ed);
        assert_eq!(fx, [] as [Effect; 0]);
        assert_eq!(text(&ed), "a");
        assert!(ed.buffer().modified());
        // The chained undo removes "a" through the group opened on the clean text.
        let (ed, fx) = undo_fx(ed);
        assert_eq!(fx, [] as [Effect; 0]);
        assert_eq!(text(&ed), "");
        assert!(!ed.buffer().modified());
    }

    use crate::{Setting, Value};

    fn config_with_undo_limit(limit: i64) -> Config {
        Config::default()
            .set(Setting::UndoLimit, Value::Int(limit))
            .unwrap()
    }

    #[test]
    fn undo_to_clean_preserves_prior_undo_storage() {
        let ed = type_char(saved(""), 'a').boundary();
        let ed = ed.with_current_buffer(|b| b.record_saved(checkpoint(1), 1 << 20));
        let ed = type_char(ed, 'b').boundary();
        let before = ed.buffer().undo().groups()[0].edits().as_ptr();
        let ed = undo(ed);
        assert!(!ed.buffer().modified());
        assert_eq!(text(&ed), "a");
        assert_eq!(ed.buffer().undo().groups()[0].edits().as_ptr(), before);
    }

    #[test]
    fn editing_back_to_saved_bytes_does_not_make_a_buffer_clean() {
        let ed = saved("A");
        let (ed, applied) = ed.replace_range(0, 1, b"B");
        assert!(applied);
        let (ed, applied) = ed.replace_range(0, 1, b"A");
        assert!(applied);
        assert_eq!(text(&ed), "A");
        assert!(ed.buffer().modified());
    }

    #[test]
    fn a_save_after_the_edit_makes_undo_modified() {
        let ed = type_char(saved(""), 'a');
        let ed = ed.with_current_buffer(|b| b.record_saved(checkpoint(1), 1 << 20));
        let ed = undo(ed);
        assert_eq!(text(&ed), "");
        assert!(ed.buffer().modified());
    }

    #[test]
    fn trimmed_history_never_reports_clean() {
        // The group opened on the clean text is trimmed away, so equal text stays "modified".
        let ed = saved("").set_config(config_with_undo_limit(1));
        let ed = type_char(ed, 'a');
        let ed = run_command(ed, |e, fx| {
            let (e, _) = e.apply(Edit::delete(0, 1));
            (e, fx)
        });
        assert_eq!(text(&ed), "");
        assert!(ed.buffer().modified());
    }

    #[test]
    fn chained_undo_stays_on_the_right_group_when_the_log_is_trimmed() {
        // Undoing c adds a 3-byte backing charge to the three 1-byte groups. The limit drops "a".
        let ed = editor_with("").set_config(config_with_undo_limit(5));
        // A command in between closes each group, so every character is its own undo step.
        let split = |ed: Editor| {
            run_command(ed, |e, fx| {
                let p = e.window().point;
                (e.move_point(p), fx)
            })
        };
        let ed = type_char(split(type_char(split(type_char(ed, 'a')), 'b')), 'c');
        let ed = undo(ed);
        assert_eq!(text(&ed), "ab");
        // The next undo must reach "b", not repeat "c" because the dropped group was not counted.
        let ed = undo(ed);
        assert_eq!(text(&ed), "a");
    }

    #[test]
    fn refused_undo_in_view_mode_stays_modified() {
        let ed = type_char(saved(""), 'a').with_current_buffer(|b| b.set_view_only(true));
        let ed = undo(ed);
        assert_eq!(text(&ed), "a");
        assert!(ed.buffer().modified());
    }

    #[test]
    fn invalid_edit_leaves_editor_unchanged() {
        let ed = editor_with("é")
            .move_point(2)
            .set_last(LastCommand::Yank { start: 0, end: 2 });
        let (ed, applied) = ed.apply(Edit::delete(1, 1));
        assert_eq!(applied, None);
        assert_eq!(text(&ed), "é");
        assert_eq!(ed.window().point, 2);
        assert_eq!(ed.last, LastCommand::Yank { start: 0, end: 2 });
        assert!(!ed.buffer().modified());
        assert_eq!(ed.buffer().undo().groups(), []);
    }

    #[test]
    fn undo_limit_charges_storage_needed_to_restore_utf8_seams() {
        let original = Doc::from_bytes(&[0xC3, b'X', 0xA9]);
        for limit in [2, 3] {
            let ed = editor_with("")
                .set_config(config_with_undo_limit(limit))
                .with_current_buffer(|b| b.with_text(original.clone()))
                .delete_only(1, 2)
                .boundary();
            assert_eq!(text(&ed), "é");
            assert_eq!(ed.buffer().undo().groups().len(), usize::from(limit == 3));
            if limit == 3 {
                let (ed, _) = ed.undo(Vec::new());
                assert_eq!(ed.buffer().text(), &original);
            }
        }
    }

    #[test]
    fn undo_limit_keeps_large_inverse_with_a_coalesced_seam() {
        let slice_len = weave_tree::MAX_SLICE_BYTES;
        let mut right = vec![b'x'; slice_len];
        right[0] = 0xA9;
        let original = crate::DocBuilder::new()
            .push_bytes(&vec![b'x'; slice_len + 1])
            .push_bytes(&right)
            .finish();
        let edit = Edit::replace(
            slice_len - weave_tree::CHUNK_CAP,
            weave_tree::CHUNK_CAP + 1,
            Doc::from_bytes(&[0xC3]),
        );
        let ed = editor_with("")
            .set_config(config_with_undo_limit(20 * 1024))
            .with_current_buffer(|b| b.with_text(original.clone()))
            .apply(edit)
            .0
            .boundary();
        assert_eq!(ed.buffer().undo().groups().len(), 1);
        let (ed, _) = ed.undo(Vec::new());
        assert_eq!(ed.buffer().text(), &original);
    }

    #[test]
    fn undo_limit_evicts_replacements_that_retain_a_full_slice_each() {
        let ed = editor_with(&"a".repeat(1024)).set_config(config_with_undo_limit(2048));
        let ed = [b"b", b"c", b"d"].into_iter().fold(ed, |ed, byte| {
            ed.apply(Edit::replace(512, 1, Doc::from_bytes(byte)))
                .0
                .boundary()
        });
        assert_eq!(ed.buffer().undo().groups().len(), 2);
        let (ed, _) = ed.undo(Vec::new());
        assert_eq!(ed.buffer().text().byte_at(512), Some(b'c'));
    }

    #[test]
    fn undo_and_undo_of_undo_remap_around_a_joined_utf8_unit() {
        let original = [0xC3, b'X', 0xA9];
        let ed = editor_with("")
            .with_current_buffer(|b| b.with_text(Doc::from_bytes(&original)).set_mark(Some(3)))
            .move_point(3);
        let ed = ed.delete_only(1, 2).boundary();
        assert_eq!(text(&ed), "é");
        let (ed, _) = ed.undo(Vec::new());
        assert_eq!(*ed.buffer().text(), Doc::from_bytes(&original));
        assert_eq!(ed.window().point, 3);
        assert_eq!(ed.buffer().mark(), Some(3));
        let (ed, _) = ed
            .set_last(LastCommand::Other)
            .begin_command()
            .undo(Vec::new());
        assert_eq!(text(&ed), "é");
        assert_eq!(ed.window().point, 2);
        assert_eq!(ed.buffer().mark(), Some(2));
    }

    #[test]
    fn replace_undoes_in_one_step() {
        let ed = editor_with("hello world");
        let (ed, _) = ed.apply(Edit::replace(6, 5, Doc::from_bytes(b"there")));
        assert_eq!(text(&ed), "hello there");
        assert_eq!(ed.buffer().undo().groups().len(), 1);
        assert_eq!(ed.buffer().undo().groups()[0].edits().len(), 1);
        let ed = undo(ed);
        assert_eq!(text(&ed), "hello world");
    }

    #[test]
    fn view_mode_blocks_edits() {
        let ed = editor_with("hello").with_current_buffer(|b| b.set_view_only(true));
        let (ed, applied) = ed.apply(Edit::insert(0, b"x".as_slice()));
        assert!(applied.is_none());
        assert_eq!(ed.message(), "Buffer is read-only");
    }

    #[test]
    fn empty_delete_only_on_view_only_is_a_noop() {
        let ed = editor_with("hello").with_current_buffer(|b| b.set_view_only(true));
        let ed = ed.delete_only(2, 2);
        assert_eq!(text(&ed), "hello");
        assert_eq!(ed.message(), "");
    }

    #[test]
    fn anchors_follow_edit() {
        let ed = editor_with("abcdef")
            .with_window(|w| Window { point: 4, ..w })
            .with_current_buffer(|b| b.set_mark(Some(2)).set_saved_point(5));
        let (ed, _) = ed.apply(Edit::insert(1, b"XYZ".as_slice()));
        assert_eq!(ed.window().point, 7);
        assert_eq!(ed.buffer().mark(), Some(5));
        assert_eq!(ed.buffer().saved_point(), 8);
    }

    #[test]
    fn anchor_snaps_to_unit_start() {
        let ed = editor_with("a\r\nb").with_window(|w| Window { point: 1, ..w });
        let (ed, _) = ed.apply(Edit::insert(0, b"x".as_slice()));
        assert_eq!(ed.window().point, 2);
    }

    #[test]
    fn editor_delete_and_kill_range_appends_consecutive() {
        let ed = Editor::new(Config::default());
        let (ed, id) = ed.add_buffer(
            "test",
            Doc::from_bytes(b"hello wonderful world"),
            Backing::None,
        );
        let ed = ed.with_window(|w| Window {
            buffer: id,
            point: 0,
            ..w
        });

        // Kill "hello "
        let ed = ed.kill_range(0, 6);
        assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"wonderful world"));
        assert_eq!(ed.kill_ring().entries(), &[Doc::from_bytes(b"hello ")]);

        // Consecutive kill "wonderful " -> should append to the same kill ring entry (I-09)
        let ed = ed.kill_range(0, 10);
        assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"world"));
        assert_eq!(
            ed.kill_ring().entries(),
            &[Doc::from_bytes(b"hello wonderful ")]
        );
    }

    #[test]
    fn amalgamating_undo_limit_sets_the_typed_group_size() {
        let ed = Editor::new(
            Config::default()
                .set(Setting::AmalgamatingUndoLimit, Value::Int(2))
                .unwrap(),
        );
        let ed = typ(ed, "abcde");
        let ed = keys(ed, "C-/");
        assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"abcd"));
        let ed = keys(ed, "C-/");
        assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"ab"));
    }

    #[test]
    fn kill_ring_max_setting_bounds_the_ring() {
        let ed = Editor::new(
            Config::default()
                .set(Setting::KillRingMax, Value::Int(1))
                .unwrap(),
        );
        let (ed, id) = ed.add_buffer("test", Doc::from_bytes(b"ab"), Backing::None);
        let ed = ed.with_window(|w| Window {
            buffer: id,
            point: 0,
            ..w
        });
        let ed = ed
            .kill_range(0, 1)
            .set_last(LastCommand::Other)
            .set_last(LastCommand::Other)
            .kill_range(0, 1);
        assert_eq!(ed.kill_ring().entries(), &[Doc::from_bytes(b"b")]);
    }

    fn soft_tabs(s: &str) -> Editor {
        let config = Config::default()
            .set(Setting::ExpandTabs, Value::Bool(true))
            .unwrap();
        Editor::new(config).with_current_buffer(|b| b.with_text(Doc::from_bytes(s.as_bytes())))
    }

    #[test]
    fn expand_tabs_inserts_spaces_to_next_stop_as_one_undo_step() {
        for (tab_width, before, spaces) in [
            (8, "", 8),
            (8, "abc", 5),
            (8, "abcdefg", 1),
            (8, "가", 6),
            (4, "", 4),
            (16, "", 16),
            #[cfg(target_pointer_width = "64")]
            (17, "가", 15),
            #[cfg(target_pointer_width = "64")]
            (255, "", 255),
        ] {
            let ed = Editor::new(
                Config::default()
                    .set(Setting::ExpandTabs, Value::Bool(true))
                    .unwrap()
                    .set(Setting::TabWidth, Value::Int(tab_width))
                    .unwrap(),
            )
            .with_current_buffer(|b| b.with_text(Doc::from_bytes(before.as_bytes())));
            let ed = ed.with_window(|w| Window {
                point: before.len(),
                ..w
            });
            let ed = type_char(ed, '\t');
            assert_eq!(text(&ed), format!("{before}{}", " ".repeat(spaces)));
            assert_eq!(ed.window().point, before.len() + spaces);
            assert_eq!(text(&undo(ed)), before);
        }
    }

    #[test]
    fn tab_is_literal_when_expand_tabs_is_off_and_other_chars_are_unchanged() {
        let ed = type_char(editor_with(""), '\t');
        assert_eq!(text(&ed), "\t");
        let ed = type_char(soft_tabs(""), 'x');
        assert_eq!(text(&ed), "x");
    }

    fn redo(ed: Editor) -> Editor {
        run_command(ed, Editor::redo)
    }

    #[test]
    fn redo_restores_consecutive_undos_in_order_and_stops_at_limit() {
        let ed = editor_with("");
        let ed = type_char(ed, 'a');
        let ed = run_command(ed, |e, fx| (e, fx));
        let ed = type_char(ed, 'b');
        let ed = run_command(ed, |e, fx| (e, fx));
        let ed = type_char(ed, 'c');

        let ed = undo(ed);
        assert_eq!(text(&ed), "ab");
        let ed = undo(ed);
        assert_eq!(text(&ed), "a");
        let ed = undo(ed);
        assert_eq!(text(&ed), "");
        // Extra undo at bottom keeps the redo chain alive.
        let ed = undo(ed);
        assert_eq!(ed.message(), "No further undo information");

        let ed = redo(ed);
        assert_eq!(text(&ed), "a");
        let ed = redo(ed);
        assert_eq!(text(&ed), "ab");
        let ed = redo(ed);
        assert_eq!(text(&ed), "abc");

        let ed = redo(ed);
        assert_eq!(text(&ed), "abc");
        assert_eq!(ed.message(), "No further redo information");
    }

    #[test]
    fn undo_after_redo_reverses_last_redo_and_broken_chain_rejects_redo() {
        let ed = editor_with("");
        let ed = type_char(ed, 'a');
        let ed = run_command(ed, |e, fx| (e, fx));
        let ed = type_char(ed, 'b');

        let ed = undo(undo(ed));
        assert_eq!(text(&ed), "");
        let ed = redo(ed);
        assert_eq!(text(&ed), "a");

        // Undo immediately after redo reverses that redo.
        let ed = undo(ed);
        assert_eq!(text(&ed), "");

        // An intervening non-undo/redo command breaks the redo chain.
        let ed = run_command(ed, |e, fx| (e.move_point(0), fx));
        let ed = redo(ed);
        assert_eq!(text(&ed), "");
        assert_eq!(ed.message(), "No further redo information");
    }

    #[test]
    fn redo_marks_clean_buffer_modified_and_undo_restores_clean() {
        let ed = type_char(saved(""), 'a');
        assert!(ed.buffer().modified());

        let ed = undo(ed);
        assert_eq!(text(&ed), "");
        assert!(!ed.buffer().modified());

        let ed = redo(ed);
        assert_eq!(text(&ed), "a");
        assert!(ed.buffer().modified());

        let ed = undo(ed);
        assert_eq!(text(&ed), "");
        assert!(!ed.buffer().modified());
    }

    #[test]
    fn redo_handles_undo_limit_trimming_without_panic() {
        let ed = Editor::new(config_with_undo_limit(4))
            .with_current_buffer(|b| b.with_text(Doc::from_bytes(b"")));
        let ed = type_char(ed, 'a');
        let ed = run_command(ed, |e, fx| (e, fx));
        let ed = type_char(ed, 'b');
        let ed = run_command(ed, |e, fx| (e, fx));
        let ed = type_char(ed, 'c');

        let ed = undo(undo(undo(ed)));
        let ed = redo(redo(redo(ed)));
        assert!(!ed.buffer().text().total_bytes().eq(&usize::MAX));
    }

    #[test]
    fn undo_and_redo_refuse_view_only_buffer_without_advancing_chain() {
        let ed = type_char(editor_with(""), 'a');
        let ed = ed.with_current_buffer(|b| b.set_view_only(true));
        let ed = undo(ed);
        assert_eq!(text(&ed), "a");
        assert_eq!(ed.message(), "Buffer is read-only");
        assert_eq!(ed.last(), LastCommand::Other);

        let ed = ed.with_current_buffer(|b| b.set_view_only(false));
        let ed = undo(ed);
        let prev_last = ed.last();
        let ed = ed.with_current_buffer(|b| b.set_view_only(true));
        let ed = redo(ed);
        assert_eq!(text(&ed), "");
        assert_eq!(ed.message(), "Buffer is read-only");
        assert_eq!(ed.last(), prev_last);

        let ed = ed.with_current_buffer(|b| b.set_view_only(false));
        let ed = redo(ed);
        assert_eq!(text(&ed), "a");
    }

    #[test]
    fn failed_undo_or_redo_does_not_preserve_yank_or_kill_chain() {
        let ed = editor_with("").set_last(LastCommand::Yank { start: 0, end: 0 });
        let ed = redo(ed);
        assert_eq!(ed.message(), "No further redo information");
        assert_eq!(ed.last(), LastCommand::Other);

        let ed = editor_with("").set_last(LastCommand::Kill);
        let ed = undo(ed);
        assert_eq!(ed.message(), "No further undo information");
        assert_eq!(ed.last(), LastCommand::Other);
    }

    #[test]
    fn undo_after_shell_done_replacement_does_not_panic() {
        let (ed, _) = step(editor_with(""), ShellDone(Ok("init1\ninit2\n".to_owned())));
        let out_id = ed
            .buffers()
            .find_by_name("*Shell Command Output*")
            .expect("output buffer")
            .id();
        let ed = switch_to(ed, out_id);
        let ed = keys(typ(ed, "a"), "C-a");
        let ed = keys(typ(ed, "b"), "C-a");
        let ed = typ(ed, "c");
        let ed = keys(ed, "C-/");
        let (ed, _) = step(ed, ShellDone(Ok("x\ny\n".to_owned())));
        let ed = keys(ed, "C-/");
        assert_eq!(text(&ed), "x\ny");
        assert_eq!(ed.message(), "No further undo information");
    }

    #[test]
    fn redo_bounds_safety_after_replacement() {
        let (ed, _) = step(editor_with(""), ShellDone(Ok("init1\ninit2\n".to_owned())));
        let out_id = ed
            .buffers()
            .find_by_name("*Shell Command Output*")
            .expect("output buffer")
            .id();
        let ed = switch_to(ed, out_id);
        let ed = keys(typ(ed, "a"), "C-a");
        let ed = keys(typ(ed, "b"), "C-a");
        let ed = typ(ed, "c");
        let ed = undo(undo(undo(ed)));
        let ed = redo(ed);
        let (ed, _) = step(ed, ShellDone(Ok("x\ny\n".to_owned())));
        let ed = redo(ed);
        assert_eq!(text(&ed), "x\ny");
        assert_eq!(ed.message(), "No further redo information");

        let stale = editor_with("z")
            .set_last(LastCommand::Redo {
                next: 5,
                remaining: 2,
            })
            .begin_command();
        let (stale, _) = stale.redo(Vec::new());
        assert_eq!(stale.message(), "No further redo information");
    }

    #[test]
    fn yank_pop_after_shell_done_does_not_overwrite_new_content() {
        let ed = editor_with("").with_kill_ring(|kr| {
            kr.push(Doc::from_bytes(b"first"), 120)
                .push(Doc::from_bytes(b"second"), 120)
        });
        let (ed, _) = step(ed, ShellDone(Ok("init1\ninit2\n".to_owned())));
        let out_id = ed
            .buffers()
            .find_by_name("*Shell Command Output*")
            .expect("output buffer")
            .id();
        let ed = switch_to(ed, out_id);
        let ed = keys(ed, "C-y");
        let (ed, _) = step(ed, ShellDone(Ok("line1\nline2\n".to_owned())));
        let (ed, _) = step(ed, Event::Run("yank-pop".to_owned()));
        assert_eq!(text(&ed), "line1\nline2");
        assert_eq!(ed.message(), "Previous command was not a yank");
    }

    #[test]
    fn save_rebases_undo_after_trimming() {
        for destination in ["f.txt", "other.txt"] {
            let mut ed = saved("");
            for (i, byte) in b"abcd".iter().enumerate() {
                ed = ed.apply(Edit::insert(i, [*byte])).0.boundary();
            }
            let ed = undo(ed).set_config(config_with_undo_limit(4));
            assert_eq!(text(&ed), "abc");
            assert_eq!(ed.buffer().undo().groups().len(), 5);
            let request = crate::effect::WriteRequest::new(
                ed.buffer().id(),
                ed.buffer().backing().resolved_path().cloned(),
                crate::FilePath::resolve("", destination),
            );
            let (ed, _) = ed.begin_write(request.clone(), Vec::new());
            let revision = ed.buffer().write_revision();
            let (ed, _) = step(
                ed,
                Event::Written {
                    request,
                    result: Ok((checkpoint(3), revision)),
                },
            );
            assert_eq!(ed.buffer().undo().groups().len(), 4);
            assert_eq!(text(&undo(ed)), "ab", "destination: {destination}");
        }
    }

    #[test]
    fn record_saved_trims_oversized_open_undo_group() {
        let ed = saved("12345");
        let (ed, _) = ed.apply(Edit::delete(0, 5));
        assert_eq!(ed.buffer().undo().groups().len(), 1);
        let ed = ed.with_current_buffer(|b| b.record_saved(checkpoint(0), 4));
        assert_eq!(ed.buffer().undo().groups(), []);
        let ed = undo(ed);
        assert_eq!(ed.message(), "No further undo information");
    }
}
