//! Incremental search and interactive query-replace commands (§9).

use crate::dispatch::{answer_char, handle_normal_key};
use crate::editor::{
    CANCEL_MESSAGE, Direction, Editor, Isearch, MatchKind, Mode, Prefix, QueryReplace,
    SearchProgress,
};
use crate::effect::Effects;
use crate::keymap::{Code, Key};
use crate::search::{self, Pattern};
use crate::undo::Edit;
use crate::{Doc, doc_range_bytes};
use alloc::borrow::ToOwned;
use alloc::format;
use alloc::string::String;

pub fn start_isearch(ed: Editor, direction: Direction, kind: MatchKind) -> Editor {
    let origin = ed.window().point;
    ed.set_mode(Mode::Isearch(Isearch {
        direction,
        kind,
        text: String::new(),
        origin,
        progress: SearchProgress::Anchor(origin),
    }))
    .set_message("I-search: ")
}

/// Keys during an incremental search. `C-s` and `C-r` move to the next match
/// in each direction. Any other non-text key ends the search, then runs normally.
#[must_use]
pub fn isearch_key(ed: Editor, key: Key, fx: Effects) -> (Editor, Effects) {
    let Mode::Isearch(mut s) = ed.mode().clone() else {
        return (ed, fx);
    };
    if key.is_cancel() {
        let ed = ed
            .set_mode(Mode::normal())
            .move_point(s.origin)
            .set_message(CANCEL_MESSAGE);
        return (ed, fx);
    }
    if key == Key::plain(Code::Enter) {
        let ed = ed.set_mode(Mode::normal()).clear_message();
        return (ed, fx);
    }
    let (ed, s) = if key == Key::ctrl('s') || key == Key::ctrl('r') {
        s.direction = if key == Key::ctrl('s') {
            Direction::Forward
        } else {
            Direction::Backward
        };
        let from = if s.direction == Direction::Forward
            && let Some(at) = s.progress.empty_hit()
        {
            resume(&ed, at, true)
        } else {
            ed.window().point
        };
        isearch_step(ed, s, from, true)
    } else if key == Key::plain(Code::Backspace) {
        s.text.pop();
        let origin = s.origin;
        isearch_step(ed, s, origin, false)
    } else if let Some(c) = key.text() {
        s.text.push(c);
        let anchor = s.progress.anchor();
        isearch_step(ed, s, anchor, false)
    } else {
        let ed = ed.set_mode(Mode::normal()).clear_message();
        return handle_normal_key(ed, Prefix::None, key, fx);
    };
    (ed.set_mode(Mode::Isearch(s)), fx)
}

/// Searches from `from` in the direction of `s` and moves point to the match.
/// With `wrap`, a miss restarts at the other end of the buffer.
fn compile_pattern(kind: MatchKind, text: &str) -> Result<Pattern, String> {
    match kind {
        MatchKind::Regex => Pattern::regex(text),
        MatchKind::Literal => Ok(Pattern::literal(text)),
    }
}

fn isearch_step(ed: Editor, mut s: Isearch, from: usize, wrap: bool) -> (Editor, Isearch) {
    s.progress = if wrap {
        s.progress.empty_hit().map_or_else(
            || SearchProgress::Anchor(s.progress.anchor()),
            SearchProgress::MissAfterEmptyHit,
        )
    } else {
        SearchProgress::Anchor(from)
    };
    if s.text.is_empty() {
        return (ed.set_message("I-search: "), s);
    }
    let pattern = match compile_pattern(s.kind, &s.text) {
        Ok(p) => p,
        Err(e) => return (ed.set_message(format!("Invalid regexp: {e}")), s),
    };
    let fold = ed.config().case_fold_search();
    let mut wrapped = false;
    let text = ed.buffer().text();
    let mut found = if !wrap && s.direction == Direction::Backward && from <= text.total_bytes() {
        pattern
            .match_at(text, from, fold)
            .map(|end| (from, end))
            .or_else(|| find_in_direction(&ed, &pattern, s.direction, from, fold))
    } else {
        find_in_direction(&ed, &pattern, s.direction, from, fold)
    };
    if found.is_none() && wrap && ed.config().isearch_wrap() {
        let other_end = if s.direction == Direction::Forward {
            0
        } else {
            ed.buffer().text().total_bytes()
        };
        found = find_in_direction(&ed, &pattern, s.direction, other_end, fold);
        wrapped = found.is_some();
    }
    let ed = if let Some((start, end)) = found {
        s.progress = SearchProgress::Hit(start, end);
        ed.move_point(if s.direction == Direction::Forward {
            end
        } else {
            start
        })
    } else {
        ed
    };
    let failing = if s.failed() { "Failing " } else { "" };
    let wrap_note = if wrapped { "Wrapped " } else { "" };
    let ed = ed.set_message(format!("{wrap_note}{failing}I-search: {}", s.text));
    (ed, s)
}

fn find_in_direction(
    ed: &Editor,
    pattern: &Pattern,
    direction: Direction,
    from: usize,
    fold: bool,
) -> Option<(usize, usize)> {
    let text = ed.buffer().text();
    match direction {
        Direction::Forward => search::find_forward(text, pattern, from, fold),
        Direction::Backward => search::find_backward(text, pattern, from, fold),
    }
}

/// Starts a query-replace session from point. Errors on a bad regexp or an empty pattern.
pub fn start_query_replace(
    ed: Editor,
    pattern: &str,
    replacement: &str,
    kind: MatchKind,
) -> (Editor, Result<(), String>) {
    // Reject read-only buffers before starting the session (I-06).
    if ed.buffer().view_only() {
        return (ed, Err("Buffer is read-only".to_owned()));
    }
    if pattern.is_empty() {
        return (ed, Err("empty pattern".to_owned()));
    }
    let pattern = match compile_pattern(kind, pattern) {
        Ok(p) => p,
        Err(e) => return (ed, Err(e)),
    };
    let fold = ed.config().case_fold_search();
    let from = ed.window().point;
    let Some(current) = search::find_forward(ed.buffer().text(), &pattern, from, fold) else {
        return (ed.set_message("No match"), Ok(()));
    };
    let q = QueryReplace {
        pattern,
        replacement: replacement.to_owned(),
        kind,
        fold,
        current,
        count: 0,
    };
    let ed = ed
        .move_point(current.1)
        .set_mode(Mode::QueryReplace(q))
        .set_message("Query replacing from point (y, n, !, q)");
    (ed, Ok(()))
}

/// Answers for query-replace: `y`/SPC replace, `n`/DEL skip, `!` replace the rest,
/// `q`/RET/`C-g` stop (A8). The whole session is one undo group.
#[must_use]
pub fn query_key(ed: Editor, key: Key) -> Editor {
    let Mode::QueryReplace(mut q) = ed.mode().clone() else {
        return ed;
    };
    let (start, end) = q.current;
    match (answer_char(ed.key_aliases(), key), key) {
        (Some('y' | ' '), _) => match replace_match(ed, &q, start, end) {
            (ed, Some(from)) => {
                q.count += 1;
                step(ed, q, from)
            }
            (ed, None) => finish(ed, &q),
        },
        (Some('n'), _)
        | (
            None,
            Key {
                code: Code::Backspace,
                ctrl: false,
                meta: false,
            },
        ) => {
            let from = resume(&ed, end, start == end);
            step(ed, q, from)
        }
        (Some('!'), _) => {
            let mut ed = ed;
            let mut current = Some((start, end));
            while let Some((s, e)) = current {
                let (next, from) = replace_match(ed, &q, s, e);
                ed = next;
                let Some(from) = from else {
                    break;
                };
                q.count += 1;
                current = search::find_forward(ed.buffer().text(), &q.pattern, from, q.fold);
            }
            finish(ed, &q)
        }
        (Some('q' | '\n'), _) => finish(ed, &q),
        (None, k) if k.is_cancel() => finish(ed, &q),
        _ => ed.set_message("Answer y, n, !, or q"),
    }
}

/// Replaces `start..end` and returns the editor and where the next search starts.
/// `None` when the buffer refuses the edit.
fn replace_match(
    ed: Editor,
    q: &QueryReplace,
    start: usize,
    end: usize,
) -> (Editor, Option<usize>) {
    let replacement = match q.kind {
        MatchKind::Regex => {
            let matched = doc_range_bytes(ed.buffer().text(), start..end);
            Doc::from_bytes(&search::expand_replacement(&q.replacement, &matched))
        }
        MatchKind::Literal => Doc::from_bytes(q.replacement.as_bytes()),
    };
    let after = start + replacement.total_bytes();
    let (ed, applied) = ed.apply(Edit::replace(start, end - start, replacement));
    if applied.is_none() {
        return (ed, None);
    }
    let ed = ed.move_point(after);
    let from = resume(&ed, after, start == end);
    (ed, Some(from))
}

/// Next search start after a match ending at `after`. An empty match must move
/// past one unit, or the search would find it again forever.
fn resume(ed: &Editor, after: usize, matched_empty: bool) -> usize {
    let text = ed.buffer().text();
    if !matched_empty {
        // An edit can join raw bytes into a unit that straddles `after`.
        text.ceil_boundary(after)
    } else if after >= text.total_bytes() {
        // Past the end: no later match can start, so the search finishes.
        text.total_bytes() + 1
    } else {
        text.next_boundary(after)
    }
}

fn step(ed: Editor, q: QueryReplace, from: usize) -> Editor {
    match search::find_forward(ed.buffer().text(), &q.pattern, from, q.fold) {
        Some(current) => ed
            .move_point(current.1)
            .set_mode(Mode::QueryReplace(QueryReplace { current, ..q })),
        None => finish(ed, &q),
    }
}

fn finish(ed: Editor, q: &QueryReplace) -> Editor {
    ed.set_mode(Mode::normal())
        .boundary()
        .set_message(format!("Replaced {} occurrence(s)", q.count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::find;
    use crate::render::scroll_with_areas;
    use crate::test_support::{keys, press, run_command, text, typ};
    use crate::{Config, Setting, Value, line_at};
    use alloc::vec;

    fn start_query(ed: Editor, pattern: &str, replacement: &str, kind: MatchKind) -> Editor {
        let (ed, result) = start_query_replace(ed, pattern, replacement, kind);
        result.unwrap();
        ed
    }

    #[test]
    fn isearch_moves_and_cancels_on_ctrl_g_and_esc() {
        for cancel in ["C-g", "ESC"] {
            let ed = typ(Editor::default(), "abc abd");
            let ed = keys(ed, "C-a C-s");
            let ed = typ(ed, "a");
            assert_eq!(ed.window().point, 1);
            let ed = typ(ed, "b");
            assert_eq!(ed.window().point, 2);
            let ed = keys(ed, "C-s");
            assert_eq!(ed.window().point, 6);
            let ed = keys(ed, "DEL");
            assert_eq!(ed.window().point, 1);
            let ed = keys(ed, cancel);
            assert_eq!(ed.window().point, 0);
            assert_eq!(ed.mode(), &Mode::normal());
            if cancel == "ESC" {
                assert_eq!(ed.message(), "Quit");
            }
        }
    }

    fn with_jamo() -> Editor {
        use crate::keymap::AliasTarget;
        let to = |s| AliasTarget::parse(s).unwrap();
        Editor::default().with_key_aliases(|a| a.alias('ㅜ', to("n")).alias('ㅂ', to("q")))
    }

    #[test]
    fn query_replace_folds_answers_and_esc_stops() {
        for stop in ["ESC", "ㅂ", "Q"] {
            let ed = typ(with_jamo(), "foo foo");
            let ed = keys(ed, "C-a");
            let ed = run_command(ed, |e, fx| {
                (start_query(e, "foo", "qux", MatchKind::Literal), fx)
            });
            let ed = if stop == "ESC" {
                keys(ed, "y ESC")
            } else {
                keys(ed, "y")
            };
            let ed = if stop == "ESC" { ed } else { typ(ed, stop) };
            assert_eq!(text(&ed), "qux foo", "{stop}");
            assert_eq!(ed.mode(), &Mode::normal(), "{stop}");
            assert_eq!(ed.message(), "Replaced 1 occurrence(s)", "{stop}");
        }
        let ed = typ(with_jamo(), "foo foo");
        let ed = keys(ed, "C-a");
        let ed = run_command(ed, |e, fx| {
            (start_query(e, "foo", "qux", MatchKind::Literal), fx)
        });
        let ed = typ(ed, "Y");
        assert_eq!(text(&ed), "qux foo");
        let ed = typ(ed, "ㅜ");
        assert_eq!(ed.mode(), &Mode::normal());
        assert_eq!(text(&ed), "qux foo");
    }

    #[test]
    fn query_replace_start_says_it_searches_from_point() {
        let ed = typ(Editor::default(), "foo");
        let ed = keys(ed, "C-a");
        let ed = start_query(ed, "foo", "qux", MatchKind::Literal);
        assert_eq!(ed.message(), "Query replacing from point (y, n, !, q)");
    }

    #[test]
    fn query_replace_unrecognized_keys_hint_and_keep_session() {
        // I-46: both unknown chars and non-character keys (arrow) hint without ending the session.
        let base = typ(Editor::default(), "foo");
        let base = keys(base, "C-a");
        let base = run_command(base, |e, fx| {
            (start_query(e, "foo", "qux", MatchKind::Literal), fx)
        });
        for key in [Key::plain(Code::Char('z')), Key::plain(Code::Up)] {
            let ed = press(base.clone(), key);
            assert!(matches!(ed.mode(), Mode::QueryReplace(_)));
            assert_eq!(ed.message(), "Answer y, n, !, or q");
            assert_eq!(text(&ed), "foo");
        }
    }

    #[test]
    fn isearch_failure_follows_the_match() {
        let ed = typ(Editor::default(), "abc");
        let ed = keys(ed, "C-a C-s");
        let ed = typ(ed, "b");
        assert!(matches!(ed.mode(), Mode::Isearch(s) if s.found() == Some((1, 2)) && !s.failed()));
        let ed = typ(ed, "z");
        assert!(matches!(ed.mode(), Mode::Isearch(s) if s.found().is_none() && s.failed()));
        assert!(ed.message().starts_with("Failing I-search"));
        let ed = keys(ed, "DEL");
        assert!(matches!(ed.mode(), Mode::Isearch(s) if s.found().is_some() && !s.failed()));
        let ed = keys(ed, "DEL");
        assert!(matches!(ed.mode(), Mode::Isearch(s) if s.found().is_none() && !s.failed()));
    }

    #[test]
    fn isearch_wraps_after_last_match() {
        let ed = typ(Editor::default(), "abc abd");
        let ed = keys(ed, "C-a C-s");
        let ed = typ(ed, "c");
        assert_eq!(ed.window().point, 3);
        let ed = keys(ed, "C-s");
        assert_eq!(ed.window().point, 3);
        assert!(ed.message().contains("Wrapped"));
    }

    #[test]
    fn isearch_wrap_off_fails_at_the_end_instead_of_wrapping() {
        let ed = Editor::new(
            Config::default()
                .set(Setting::IsearchWrap, Value::Bool(false))
                .unwrap(),
        );
        let ed = typ(ed, "abc abd");
        let ed = keys(ed, "C-a C-s");
        let ed = typ(ed, "c");
        assert_eq!(ed.window().point, 3);
        let ed = keys(ed, "C-s");
        assert_eq!(ed.window().point, 3);
        assert!(!ed.message().contains("Wrapped"));
        assert!(ed.message().starts_with("Failing I-search"));
    }

    #[test]
    fn isearch_regexp_extends_pattern() {
        let ed = typ(Editor::default(), "x1 x22");
        let ed = keys(ed, "C-a");
        let (ed, _) = find("isearch-forward-regexp").unwrap()(ed);
        let ed = typ(ed, "x[0-9]*");
        assert_eq!(ed.window().point, 2);
    }

    #[test]
    fn query_replace_answers_each_match() {
        let ed = typ(Editor::default(), "foo bar foo baz foo");
        let ed = keys(ed, "C-a");
        let ed = run_command(ed, |e, fx| {
            (start_query(e, "foo", "qux", MatchKind::Literal), fx)
        });
        let ed = keys(ed, "y");
        assert_eq!(text(&ed), "qux bar foo baz foo");
        let ed = keys(ed, "n");
        let ed = keys(ed, "y");
        assert_eq!(text(&ed), "qux bar foo baz qux");
        assert_eq!(
            ed.mode(),
            &Mode::Normal {
                prefix: Prefix::None
            }
        );
        // The whole session is one undo group.
        let ed = keys(ed, "C-/");
        assert_eq!(text(&ed), "foo bar foo baz foo");
    }

    #[test]
    fn query_replace_empty_matches_terminate() {
        let ed = typ(Editor::default(), "ab");
        let ed = keys(ed, "C-a");
        let ed = run_command(ed, |e, fx| {
            (start_query(e, "x*", "-", MatchKind::Regex), fx)
        });
        let ed = keys(ed, "!");
        assert_eq!(text(&ed), "-a-b-");
    }

    #[test]
    fn bulk_query_replace_keeps_small_inverses_undoable() {
        use crate::{Doc, MAX_SLICE_BYTES};

        const MATCHES: usize = 257;
        let mut bytes = vec![b'a'; MATCHES * MAX_SLICE_BYTES];
        for chunk in bytes.as_chunks_mut::<MAX_SLICE_BYTES>().0 {
            chunk[MAX_SLICE_BYTES / 2] = b'X';
        }
        let original = Doc::from_bytes(&bytes);
        let ed = Editor::default()
            .set_config(
                Config::default()
                    .set(Setting::CaseFoldSearch, Value::Bool(false))
                    .unwrap(),
            )
            .with_current_buffer(|b| b.with_text(original.clone()));
        let ed = keys(start_query(ed, "X", "Y", MatchKind::Literal), "!");
        assert_eq!(ed.message(), "Replaced 257 occurrence(s)");
        assert_eq!(ed.buffer().text().byte_at(MAX_SLICE_BYTES / 2), Some(b'Y'));
        let ed = keys(ed, "C-/");
        assert_eq!(ed.buffer().text(), &original);
    }

    #[test]
    fn query_replace_continues_after_joining_utf8_bytes() {
        let ed = Editor::default()
            .with_current_buffer(|b| b.with_text(Doc::from_bytes(&[0xC3, b'X', 0xA9, b'X'])))
            .move_point(1);
        let ed = start_query(ed, "X*", "", MatchKind::Regex);
        let ed = keys(ed, "!");
        assert_eq!(text(&ed), "é");
        assert_eq!(ed.message(), "Replaced 3 occurrence(s)");
    }

    #[test]
    fn query_replace_regexp_bang_and_ampersand() {
        let ed = typ(Editor::default(), "a1 a2");
        let ed = keys(ed, "C-a");
        let ed = run_command(ed, |e, fx| {
            (start_query(e, "a[0-9]", "<&>", MatchKind::Regex), fx)
        });
        let ed = keys(ed, "!");
        assert_eq!(text(&ed), "<a1> <a2>");

        let lit = typ(Editor::default(), "a1 a2");
        let lit = keys(lit, "C-a");
        let lit = run_command(lit, |e, fx| {
            (start_query(e, "a1", "<&>", MatchKind::Literal), fx)
        });
        let lit = keys(lit, "!");
        assert_eq!(text(&lit), "<&> a2");

        let esc = typ(Editor::default(), "a1 a2");
        let esc = keys(esc, "C-a");
        let esc = run_command(esc, |e, fx| {
            (start_query(e, "a[0-9]", "\\&", MatchKind::Regex), fx)
        });
        let esc = keys(esc, "!");
        assert_eq!(text(&esc), "& &");
    }

    #[test]
    fn literal_query_replace_resumes_after_inserted_bytes_or_deletion() {
        for (replacement, expected) in [("나&x", "나&x가나&x"), ("", "가")] {
            let ed = keys(typ(Editor::default(), "x가x"), "C-a");
            let ed = keys(start_query(ed, "x", replacement, MatchKind::Literal), "!");
            assert_eq!(text(&ed), expected);
            assert_eq!(ed.window().point, expected.len());
            assert_eq!(ed.mode(), &Mode::normal());
            assert_eq!(text(&keys(ed, "C-/")), "x가x");
        }
    }

    #[test]
    fn query_replace_refuses_view_only() {
        let ed = typ(Editor::default(), "foo");
        let ed = ed.with_current_buffer(|b| b.set_view_only(true));
        let (ed, result) = start_query_replace(ed, "foo", "bar", MatchKind::Literal);
        assert_eq!(result, Err("Buffer is read-only".to_owned()));
        assert_eq!(text(&ed), "foo");
        assert_eq!(
            ed.mode(),
            &Mode::Normal {
                prefix: Prefix::None
            }
        );
    }

    #[test]
    fn query_replace_ctrl_g_keeps_one_group() {
        let ed = typ(Editor::default(), "foo foo foo");
        let ed = keys(ed, "C-a");
        let ed = run_command(ed, |e, fx| {
            (start_query(e, "foo", "qux", MatchKind::Literal), fx)
        });
        let ed = keys(ed, "y y C-g");
        assert_eq!(text(&ed), "qux qux foo");
        // Replacements made before C-g stay, and one undo restores them all.
        let ed = keys(ed, "C-/");
        assert_eq!(text(&ed), "foo foo foo");
    }

    #[test]
    fn query_replace_moves_point_and_scroll_reveals_offscreen_matches() {
        use core::fmt::Write;

        let mut content = String::new();
        for i in 0..50 {
            if i == 30 || i == 42 {
                writeln!(content, "line {i:02} hit").unwrap();
            } else {
                writeln!(content, "line {i:02}").unwrap();
            }
        }
        let ed = Editor::default()
            .with_current_buffer(|b| b.with_text(Doc::from_bytes(content.as_bytes())))
            .move_point(0);
        // rows = 12 => body area height 11 => window.height = 10.
        let ed = scroll_with_areas(ed, 80, 12).0;
        assert_eq!(ed.window().height, 10);
        assert_eq!(ed.window().top, 0);

        let ed = run_command(ed, |e, fx| {
            (start_query(e, "hit", "rep", MatchKind::Literal), fx)
        });
        assert_eq!(line_at(ed.buffer().text(), ed.window().point), 30);
        let ed = scroll_with_areas(ed, 80, 12).0;
        let top_line = line_at(ed.buffer().text(), ed.window().top);
        let point_line = line_at(ed.buffer().text(), ed.window().point);
        assert!(point_line >= top_line && point_line - top_line < 10);

        let ed = keys(ed, "n");
        assert_eq!(line_at(ed.buffer().text(), ed.window().point), 42);
        let ed = scroll_with_areas(ed, 80, 12).0;
        let top_line = line_at(ed.buffer().text(), ed.window().top);
        let point_line = line_at(ed.buffer().text(), ed.window().point);
        assert!(point_line >= top_line && point_line - top_line < 10);
    }

    #[test]
    fn isearch_ctrl_s_advances_past_zero_width_matches_and_wraps() {
        let ed = typ(Editor::default(), "abc\ndef");
        let ed = keys(ed, "C-p C-a");
        let (ed, _) = find("isearch-forward-regexp").unwrap()(ed);
        let ed = typ(ed, "^");
        assert_eq!(ed.window().point, 0);
        assert!(matches!(ed.mode(), Mode::Isearch(s) if s.found() == Some((0, 0))));

        let ed = keys(ed, "C-s");
        assert_eq!(ed.window().point, 4);
        assert!(matches!(ed.mode(), Mode::Isearch(s) if s.found() == Some((4, 4))));

        let ed = keys(ed, "C-s");
        assert_eq!(ed.window().point, 0);
        assert!(ed.message().contains("Wrapped"));
        assert!(matches!(ed.mode(), Mode::Isearch(s) if s.found() == Some((0, 0))));
    }

    #[test]
    fn isearch_failed_backward_repeat_keeps_forward_zero_width_progress() {
        let ed = Editor::new(
            Config::default()
                .set(Setting::IsearchWrap, Value::Bool(false))
                .unwrap(),
        );
        let ed = typ(ed, "a\nb").move_point(0);
        let ed = typ(start_isearch(ed, Direction::Forward, MatchKind::Regex), "^");
        assert!(matches!(ed.mode(), Mode::Isearch(s) if s.found() == Some((0, 0))));

        let ed = keys(ed, "C-r");
        assert!(ed.message().starts_with("Failing"));
        assert_eq!(ed.window().point, 0);
        assert!(matches!(ed.mode(), Mode::Isearch(s) if s.found().is_none()));

        let ed = keys(ed, "C-s");
        assert_eq!(ed.window().point, 2);
        assert!(matches!(ed.mode(), Mode::Isearch(s) if s.found() == Some((2, 2))));
    }

    #[test]
    fn isearch_zero_width_at_eof_stays_failed_when_wrap_is_off() {
        let ed = Editor::new(
            Config::default()
                .set(Setting::IsearchWrap, Value::Bool(false))
                .unwrap(),
        );
        let ed = keys(typ(ed, "abc"), "C-a");
        let ed = typ(start_isearch(ed, Direction::Forward, MatchKind::Regex), "$");
        assert!(matches!(ed.mode(), Mode::Isearch(s) if s.found() == Some((3, 3))));
        let ed = keys(ed, "C-s");
        assert!(ed.message().starts_with("Failing"));
        let ed = keys(ed, "C-s");
        assert!(ed.message().starts_with("Failing"));
        assert_eq!(ed.window().point, 3);
    }

    #[test]
    fn isearch_exit_via_nontext_key_clears_message() {
        let ed = typ(Editor::default(), "abc");
        let ed = keys(ed, "C-a C-s");
        let ed = typ(ed, "z");
        assert!(ed.message().starts_with("Failing I-search"));
        let ed = keys(ed, "right");
        assert_eq!(ed.mode(), &Mode::normal());
        assert_eq!(ed.message(), "");
    }
}
