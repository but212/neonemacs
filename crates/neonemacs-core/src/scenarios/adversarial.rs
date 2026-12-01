//! Adversarial stress and invariant tests for core commands (§3, §4, §6, §8, §9).
//! Tests edge cases, hostile key sequences, mode transitions, and boundary conditions.

use crate::commands::BUILTINS;
use crate::commands::find;
use crate::editor::{Editor, Mode, Prefix, Window};
use crate::test_support::{keys, set_mark, text, typ};
use alloc::vec::Vec;

#[test]
fn empty_buffer_all_builtins_do_not_panic() {
    // Every single built-in command must be safe against a completely empty buffer.
    for (name, builtin) in BUILTINS {
        let ed = Editor::default();
        let fx = Vec::new();
        let (result_ed, _) = builtin(ed, fx);
        // Editor must still have a valid buffer and valid point
        assert_eq!(
            result_ed.window().point,
            0,
            "Builtin '{name}' moved point unexpectedly on empty buffer"
        );
    }
}

#[test]
fn hostile_out_of_bounds_and_multibyte_point_recovery() {
    let forward_char = find("forward-char").unwrap();
    let delete_char = find("delete-char").unwrap();
    let delete_backward_char = find("delete-backward-char").unwrap();

    // UTF-8 Korean: each character is 3 bytes: 가(0..3), 나(3..6), 다(6..9)
    let ed = typ(Editor::default(), "가나다");

    // Force point into the middle of a 3-byte UTF-8 character (point = 1 or 2)
    let bad_ed = ed.with_window(|w| Window { point: 1, ..w });
    let (after_fwd, _) = forward_char(bad_ed, Vec::new());
    // next_boundary from 1 should safely snap or move to next character boundary (3)
    assert_eq!(after_fwd.window().point, 3);

    let bad_ed2 = typ(Editor::default(), "가나다").with_window(|w| Window { point: 1, ..w });
    let (after_del, _) = delete_char(bad_ed2, Vec::new());
    // Deleting from middle of unit should delete to boundary without panic
    assert!(after_del.window().point <= after_del.buffer().text().total_bytes());

    // Force point way past end of buffer (e.g. 9999)
    let oob_ed = typ(Editor::default(), "가나다").with_window(|w| Window { point: 9999, ..w });
    let (after_bkwd, _) = delete_backward_char(oob_ed, Vec::new());
    assert!(after_bkwd.window().point <= after_bkwd.buffer().text().total_bytes());

    let ed = typ(Editor::default(), "abc").move_point(9999);
    assert_eq!(ed.window().point, 3);
    assert_eq!(text(&ed.self_insert('x')), "abcx");

    let oob_ed = typ(Editor::default(), "abc").with_window(|w| Window { point: 9999, ..w });
    assert_eq!(text(&oob_ed.self_insert('!')), "abc!");
}

#[test]
fn prompt_hostile_backspaces_and_cancellation() {
    let mut ed = Editor::default();
    // Enter M-x prompt
    ed = keys(ed, "M-x");
    assert!(matches!(ed.mode(), Mode::Prompt(_)));

    // Spam backspaces on empty prompt - must not underflow or panic
    for _ in 0..10 {
        ed = keys(ed, "DEL");
    }
    if let Mode::Prompt(p) = ed.mode() {
        assert_eq!(p.input(), "");
    } else {
        panic!("Prompt mode lost after DEL");
    }

    // Type partial, then cancel with C-g
    ed = typ(ed, "nonexistent-command-12345");
    ed = keys(ed, "C-g");
    assert_eq!(
        ed.mode(),
        &Mode::Normal {
            prefix: Prefix::None
        }
    );
    assert_eq!(ed.message(), "Quit");

    // Empty RET on goto-line should fail gracefully
    let ed = keys(Editor::default(), "M-x");
    let ed = typ(ed, "goto-line");
    let ed = keys(ed, "RET");
    assert!(matches!(ed.mode(), Mode::Prompt(_)));
    let ed = keys(ed, "RET");
    assert_eq!(ed.message(), "Not a line number: ");

    // Garbage non-number string on goto-line
    let ed = keys(Editor::default(), "M-x");
    let ed = typ(ed, "goto-line");
    let ed = keys(ed, "RET");
    let ed = typ(ed, "not_a_number");
    let ed = keys(ed, "RET");
    assert_eq!(ed.message(), "Not a line number: not_a_number");

    // Empty RET on shell-command prompt must be a clean no-op
    let ed = keys(Editor::default(), "M-x");
    let ed = typ(ed, "shell-command");
    let ed = keys(ed, "RET");
    assert!(matches!(ed.mode(), Mode::Prompt(_)));
    let ed = keys(ed, "RET");
    assert_eq!(
        ed.mode(),
        &Mode::Normal {
            prefix: Prefix::None
        }
    );
}

#[test]
fn isearch_invalid_regex_and_rapid_reversals() {
    let mut ed = typ(Editor::default(), "alpha beta gamma alpha");

    // Start regex isearch
    ed = keys(ed, "M-x");
    ed = typ(ed, "isearch-forward-regexp");
    ed = keys(ed, "RET");
    assert!(matches!(ed.mode(), Mode::Isearch(_)));

    // Type invalid regex: open bracket "["
    ed = typ(ed, "[");
    assert!(ed.message().contains("Invalid regexp"));

    // Continue typing broken regex, then backspace it away
    ed = typ(ed, "*+?(");
    assert!(ed.message().contains("Invalid regexp"));
    ed = keys(ed, "DEL DEL DEL DEL DEL");
    assert_eq!(ed.message(), "I-search: ");

    // Forward and backward flip without pattern
    ed = keys(ed, "C-s C-r C-s C-r");
    assert!(matches!(ed.mode(), Mode::Isearch(_)));

    // Cancel restores origin
    let start_p = ed.window().point;
    ed = typ(ed, "gamma");
    assert_ne!(ed.window().point, start_p);
    ed = keys(ed, "C-g");
    assert_eq!(ed.window().point, start_p);
    assert_eq!(
        ed.mode(),
        &Mode::Normal {
            prefix: Prefix::None
        }
    );
}

#[test]
fn kill_ring_empty_and_illegal_operations() {
    let yank = find("yank").unwrap();
    let yank_pop = find("yank-pop").unwrap();
    let kill_region = find("kill-region").unwrap();
    let kill_ring_save = find("kill-ring-save").unwrap();

    // 1. Yank on empty kill ring
    let (ed1, _) = yank(Editor::default(), Vec::new());
    assert_eq!(ed1.message(), "Kill ring is empty");

    // 2. Yank-pop when last command was not yank
    let (ed2, _) = yank_pop(Editor::default(), Vec::new());
    assert_eq!(ed2.message(), "Previous command was not a yank");

    // 3. Kill-region without mark
    let (ed3, _) = kill_region(Editor::default(), Vec::new());
    assert_eq!(ed3.message(), "The mark is not set now");

    // 4. Kill-ring-save without mark
    let (ed4, _) = kill_ring_save(Editor::default(), Vec::new());
    assert_eq!(ed4.message(), "The mark is not set now");

    // 5. Normal kill-ring-save (M-w) with mark sets kill ring but keeps text
    let mut ed5 = typ(Editor::default(), "hello world");
    ed5 = set_mark(keys(ed5, "C-a"));
    ed5 = keys(ed5, "C-f C-f C-f C-f C-f"); // mark "hello"
    let (ed5, _) = kill_ring_save(ed5, Vec::new());
    assert_eq!(text(&ed5), "hello world");
    assert_eq!(
        ed5.kill_ring().entries(),
        &[crate::Doc::from_bytes(b"hello")]
    );
}

#[test]
fn massive_kill_pop_and_undo_reversibility() {
    let yank_pop = find("yank-pop").unwrap();
    let initial_text = "The quick brown fox jumps over the lazy dog.\nSecond line.\nThird line.";
    let mut ed = typ(Editor::default(), initial_text);

    // Kill "The quick " on line 1 via survival bindings + M-x set-mark-command.
    ed = set_mark(keys(ed, "C-p C-p C-a"));
    for _ in 0..10 {
        ed = keys(ed, "C-f");
    }
    ed = keys(ed, "C-w");
    assert_eq!(
        ed.kill_ring().entries(),
        &[crate::Doc::from_bytes(b"The quick ")]
    );

    // Move to line 2 (non-kill command breaks kill amalgamation) and kill "Second line.".
    ed = set_mark(keys(ed, "C-n C-a"));
    ed = keys(ed, "C-e C-w");
    assert_eq!(
        ed.kill_ring().entries(),
        &[
            crate::Doc::from_bytes(b"The quick "),
            crate::Doc::from_bytes(b"Second line."),
        ]
    );

    // Insert text, yank the latest kill ("Second line."), then yank-pop to "The quick ".
    ed = typ(ed, "INSERTED ");
    ed = keys(ed, "C-y");
    assert_eq!(
        text(&ed),
        "brown fox jumps over the lazy dog.\nINSERTED Second line.\nThird line."
    );
    let (next, _) = crate::dispatch::command(ed, Vec::new(), yank_pop);
    ed = next;
    assert_eq!(
        text(&ed),
        "brown fox jumps over the lazy dog.\nINSERTED The quick \nThird line."
    );
    assert_eq!(
        ed.kill_ring().entries(),
        &[
            crate::Doc::from_bytes(b"Second line."),
            crate::Doc::from_bytes(b"The quick "),
        ]
    );

    // Undo all operations back to the initial state.
    let mut steps = 0;
    let initial_doc = crate::Doc::from_bytes(initial_text.as_bytes());
    while *ed.buffer().text() != initial_doc && steps < 50 {
        ed = keys(ed, "C-/");
        steps += 1;
    }
    assert_eq!(
        text(&ed),
        initial_text,
        "Undo failed to perfectly recover initial state within {steps} steps"
    );
}

#[test]
fn view_mode_toggle_and_protection() {
    let view_mode = find("view-mode").unwrap();

    let ed = typ(Editor::default(), "immutable text");
    assert!(!ed.buffer().view_only());

    // Toggle view-mode ON
    let (mut ed, _) = view_mode(ed, Vec::new());
    assert!(ed.buffer().view_only());
    assert_eq!(ed.message(), "View mode on");

    // Attempting edits while view-mode is on must be blocked
    ed = typ(ed, "a");
    assert_eq!(text(&ed), "immutable text");
    assert_eq!(ed.message(), "Buffer is read-only");

    // Toggle view-mode OFF
    let (mut ed, _) = view_mode(ed, Vec::new());
    assert!(!ed.buffer().view_only());
    assert_eq!(ed.message(), "View mode off");

    // Now edits should succeed
    ed = typ(ed, "!");
    assert_eq!(text(&ed), "immutable text!");
}

#[test]
fn buffer_prompt_hostile_names_and_lifecycle() {
    let switch_to_buffer = find("switch-to-buffer").unwrap();
    let kill_buffer = find("kill-buffer").unwrap();

    // 1. switch-to-buffer with empty name is no-op
    let (ed, _) = switch_to_buffer(Editor::default(), Vec::new());
    assert!(matches!(ed.mode(), Mode::Prompt(_)));
    let ed = keys(ed, "RET");
    assert_eq!(ed.buffers().len(), 1);

    // 2. switch-to-buffer with new name creates buffer
    let (ed, _) = switch_to_buffer(ed, Vec::new());
    let ed = typ(ed, "novel_buf");
    let ed = keys(ed, "RET");
    assert_eq!(ed.buffers().len(), 2);
    assert_eq!(ed.buffer().name(), "novel_buf");

    // 3. kill-buffer with nonexistent name reports error
    let (ed, _) = kill_buffer(ed, Vec::new());
    let ed = typ(ed, "ghost_buf");
    let ed = keys(ed, "RET");
    assert_eq!(ed.message(), "No buffer named ghost_buf");
    assert_eq!(ed.buffers().len(), 2);

    // 4. kill-buffer with empty input targets current buffer
    let (ed, _) = kill_buffer(ed, Vec::new());
    let ed = keys(ed, "RET");
    assert_eq!(ed.buffers().len(), 1);
    assert_ne!(ed.buffer().name(), "novel_buf");
}

#[test]
fn split_window_right_and_motion_boundaries() {
    let split_window_right = find("split-window-right").unwrap();

    let mut ed = typ(Editor::default(), "single line");

    // split_window_right
    let (ed_split, _) = split_window_right(ed, Vec::new());
    assert_eq!(ed_split.windows().leaf_count(), 2);

    // motion boundary messages
    ed = typ(Editor::default(), "hello\nworld");
    // At line 2, next_line hits end of buffer
    ed = keys(ed, "C-n");
    assert_eq!(ed.message(), "End of buffer");

    // Go to top, previous_line hits beginning of buffer
    ed = keys(ed, "C-p C-p");
    assert_eq!(ed.message(), "Beginning of buffer");
}

#[test]
fn hostile_fuzz_sequence_no_panic() {
    enum Step {
        Keys(&'static str),
        Mx(&'static str),
        MxCancel(&'static str),
        Builtin(&'static str),
    }

    let mut ed = Editor::default();
    // Only exercise survival bindings and real built-ins via M-x / run_command (never unbound keys).
    let steps = [
        Step::Keys("C-x"),
        Step::Keys("C-g"),
        Step::Keys("M-x"),
        Step::Keys("C-g"),
        Step::Keys("C-s"),
        Step::Keys("C-g"),
        Step::Mx("set-mark-command"),
        Step::Keys("C-f"),
        Step::Keys("C-w"),
        Step::Mx("set-mark-command"),
        Step::Keys("C-a"),
        Step::Keys("M-w"),
        Step::Keys("C-y"),
        Step::Builtin("yank-pop"),
        Step::Keys("C-/"),
        Step::Builtin("redo"),
        Step::Keys("C-_"),
        Step::Keys("C-a"),
        Step::Keys("C-e"),
        Step::Keys("C-n"),
        Step::Keys("C-p"),
        Step::Keys("DEL"),
        Step::Keys("RET"),
        Step::Keys("C-d"),
        Step::Keys("C-x C-s"),
        Step::MxCancel("switch-to-buffer"),
        Step::MxCancel("kill-buffer"),
        Step::Mx("split-window-below"),
        Step::Mx("split-window-right"),
        Step::Mx("other-window"),
        Step::Mx("delete-other-windows"),
        Step::Mx("recenter"),
        Step::Mx("toggle-eol"),
        Step::Mx("view-mode"),
        Step::Mx("view-mode"),
    ];

    // Execute arbitrary hostile interleavings
    for _ in 0..3 {
        for step in &steps {
            ed = match *step {
                Step::Keys(seq) => keys(ed, seq),
                Step::Mx(cmd) => keys(typ(keys(ed, "M-x"), cmd), "RET"),
                Step::MxCancel(cmd) => keys(typ(keys(ed, "M-x"), cmd), "RET C-g"),
                Step::Builtin(cmd) => {
                    crate::dispatch::command(ed, Vec::new(), find(cmd).unwrap()).0
                }
            };
            ed = typ(ed, "가a ");
        }
    }

    // Must never panic, buffer must remain intact and valid UTF-8
    assert!(ed.buffers().len() >= 1);
    assert!(ed.window().point <= ed.buffer().text().total_bytes());
    assert!(ed.buffer().text().is_boundary(ed.window().point));
    assert!(ed.buffer().text().total_bytes() > 0);
}

#[test]
fn prompt_hostile_tab_completion_and_common_prefix() {
    let mut ed = Editor::default();
    ed = keys(ed, "M-x");
    assert!(matches!(ed.mode(), Mode::Prompt(_)));

    // Spam TAB on empty prompt: candidate note produced without crash or input corruption
    ed = keys(ed, "TAB TAB TAB");
    if let Mode::Prompt(p) = ed.mode() {
        assert_eq!(p.input(), "");
    } else {
        panic!("Prompt mode lost on empty TAB spam");
    }

    // "is" matches isearch-backward, isearch-backward-regexp, isearch-forward, isearch-forward-regexp
    ed = typ(ed, "is");
    ed = keys(ed, "TAB");
    if let Mode::Prompt(p) = ed.mode() {
        assert_eq!(p.input(), "isearch-");
    }
    // Candidate list note must include options with their key bindings
    assert!(ed.message().contains("isearch-forward"));
    assert!(ed.message().contains("isearch-backward"));

    // Repeated TAB on already-common prefix must be idempotent
    ed = keys(ed, "TAB");
    if let Mode::Prompt(p) = ed.mode() {
        assert_eq!(p.input(), "isearch-");
    }

    // Narrow down with 'b' -> isearch-b -> TAB expands to isearch-backward
    ed = typ(ed, "b");
    ed = keys(ed, "TAB");
    if let Mode::Prompt(p) = ed.mode() {
        assert_eq!(p.input(), "isearch-backward");
    }

    // Narrow down to unique candidate "-r" -> isearch-backward-regexp
    ed = typ(ed, "-r");
    ed = keys(ed, "TAB");
    if let Mode::Prompt(p) = ed.mode() {
        assert_eq!(p.input(), "isearch-backward-regexp");
    }

    // Completely nonexistent prefix TAB reports "No match" without destroying input
    ed = typ(ed, "xyz_not_a_command");
    ed = keys(ed, "TAB");
    assert_eq!(ed.message(), "No match");
    if let Mode::Prompt(p) = ed.mode() {
        assert_eq!(p.input(), "isearch-backward-regexpxyz_not_a_command");
    }

    // C-g cancels gracefully
    ed = keys(ed, "C-g");
    assert_eq!(
        ed.mode(),
        &Mode::Normal {
            prefix: Prefix::None
        }
    );
    assert_eq!(ed.message(), "Quit");
}

#[test]
fn prompt_buffer_completion_and_existing_buffer_switch() {
    let mut ed = Editor::default();

    // Create multiple buffers including Korean multibyte names
    let switch_to_buffer = find("switch-to-buffer").unwrap();
    let (e, _) = switch_to_buffer(ed, Vec::new());
    let e = typ(e, "work_log_2026");
    ed = keys(e, "RET");

    let (e, _) = switch_to_buffer(ed, Vec::new());
    let e = typ(e, "work_log_archive");
    ed = keys(e, "RET");

    let (e, _) = switch_to_buffer(ed, Vec::new());
    let e = typ(e, "한글_문서_1");
    ed = keys(e, "RET");

    let (e, _) = switch_to_buffer(ed, Vec::new());
    let e = typ(e, "한글_문서_2");
    ed = keys(e, "RET");

    // 1. Buffer completion on "work_l" expands to common prefix "work_log_"
    let (e, _) = switch_to_buffer(ed, Vec::new());
    let e = typ(e, "work_l");
    let mut e = keys(e, "TAB");
    if let Mode::Prompt(p) = e.mode() {
        assert_eq!(p.input(), "work_log_");
    }
    assert!(e.message().contains("work_log_2026"));
    assert!(e.message().contains("work_log_archive"));

    // 2. Select existing buffer "work_log_2026" via completion
    e = typ(e, "2");
    e = keys(e, "TAB");
    if let Mode::Prompt(p) = e.mode() {
        assert_eq!(p.input(), "work_log_2026");
    }
    ed = keys(e, "RET");
    assert_eq!(ed.buffer().name(), "work_log_2026");

    // 3. Multibyte UTF-8 buffer completion on "한글_"
    let (e, _) = switch_to_buffer(ed, Vec::new());
    let e = typ(e, "한글_");
    let mut e = keys(e, "TAB");
    if let Mode::Prompt(p) = e.mode() {
        assert_eq!(p.input(), "한글_문서_");
    }
    assert!(e.message().contains("한글_문서_1"));
    assert!(e.message().contains("한글_문서_2"));

    // Select existing Hangul buffer "한글_문서_1"
    e = typ(e, "1");
    e = keys(e, "TAB");
    if let Mode::Prompt(p) = e.mode() {
        assert_eq!(p.input(), "한글_문서_1");
    }
    ed = keys(e, "RET");
    assert_eq!(ed.buffer().name(), "한글_문서_1");

    // 4. Buffer completion with no match
    let (e, _) = switch_to_buffer(ed, Vec::new());
    let e = typ(e, "nonexistent_prefix_999");
    let e = keys(e, "TAB");
    assert_eq!(e.message(), "No match");
    ed = keys(e, "C-g");

    // 5. kill-buffer with completion
    let kill_buffer = find("kill-buffer").unwrap();
    let (e, _) = kill_buffer(ed, Vec::new());
    let e = typ(e, "work_log_a");
    let e = keys(e, "TAB");
    if let Mode::Prompt(p) = e.mode() {
        assert_eq!(p.input(), "work_log_archive");
    }
    let initial_count = e.buffers().len();
    ed = keys(e, "RET");
    assert_eq!(ed.buffers().len(), initial_count - 1);
    assert!(!ed.buffers().iter().any(|b| b.name() == "work_log_archive"));
}

#[test]
fn prompt_query_replace_chained_adversarial() {
    // Empty search pattern via prompt
    let ed0 = keys(typ(Editor::default(), "foo bar foo"), "M-x");
    let ed0 = keys(typ(ed0, "query-replace"), "RET RET");
    assert_eq!(ed0.message(), "Query replace needs a pattern");
    assert_eq!(
        ed0.mode(),
        &Mode::Normal {
            prefix: Prefix::None
        }
    );

    let mut ed = typ(Editor::default(), "alpha beta alpha gamma");

    // Boundary check: Point is at end of buffer -> query-replace has no match forward
    ed = keys(ed, "M-x");
    ed = typ(ed, "query-replace");
    ed = keys(ed, "RET");
    ed = typ(ed, "alpha");
    ed = keys(ed, "RET");
    ed = typ(ed, "delta");
    ed = keys(ed, "RET");
    assert_eq!(ed.message(), "No match");
    assert_eq!(
        ed.mode(),
        &Mode::Normal {
            prefix: Prefix::None
        }
    );

    // Move to beginning and perform two-stage prompt query-replace: from -> to -> replace
    ed = keys(ed, "C-a");
    ed = keys(ed, "M-x");
    ed = typ(ed, "query-replace");
    ed = keys(ed, "RET");
    assert!(matches!(ed.mode(), Mode::Prompt(_)));
    assert_eq!(ed.message(), "Query replace: ");

    ed = typ(ed, "alpha");
    ed = keys(ed, "RET");
    assert!(matches!(ed.mode(), Mode::Prompt(_)));
    assert_eq!(ed.message(), "Query replace alpha with: ");

    ed = typ(ed, "delta");
    ed = keys(ed, "RET");
    assert!(matches!(ed.mode(), Mode::QueryReplace(_)));

    // '!' replaces all occurrences
    ed = keys(ed, "!");
    assert_eq!(text(&ed), "delta beta delta gamma");
    assert_eq!(
        ed.mode(),
        &Mode::Normal {
            prefix: Prefix::None
        }
    );

    // Hostile regex syntax error in query-replace-regexp
    ed = keys(ed, "M-x");
    ed = typ(ed, "query-replace-regexp");
    ed = keys(ed, "RET");
    ed = typ(ed, "[a-"); // Broken unclosed class regex
    ed = keys(ed, "RET");
    ed = typ(ed, "repl");
    ed = keys(ed, "RET");
    // Invalid regex must be caught gracefully and reported in the echo area without panic
    assert_eq!(ed.message(), "unclosed [");
    assert_eq!(
        ed.mode(),
        &Mode::Normal {
            prefix: Prefix::None
        }
    );
}

#[test]
fn isearch_backward_extends_pattern_at_position_zero_and_current_match() {
    let isearch_backward = find("isearch-backward").unwrap();

    // 1. Backward search from 0 typing letters must not immediately fail
    let mut ed = typ(Editor::default(), "hello world");
    ed = ed.move_point(0);
    let (after_start, _) = isearch_backward(ed, Vec::new());
    ed = after_start;
    assert!(matches!(ed.mode(), Mode::Isearch(_)));
    ed = typ(ed, "h");
    assert_eq!(ed.window().point, 0);
    assert_eq!(ed.message(), "I-search: h");
    ed = typ(ed, "e");
    assert_eq!(ed.window().point, 0);
    assert_eq!(ed.message(), "I-search: he");
    ed = typ(ed, "l");
    assert_eq!(ed.window().point, 0);
    assert_eq!(ed.message(), "I-search: hel");

    // 2. Extending pattern on a match found by backward search must stay on current match
    let mut ed2 = typ(Editor::default(), "test test");
    ed2 = ed2.move_point(9);
    let (after_start2, _) = isearch_backward(ed2, Vec::new());
    ed2 = after_start2;
    ed2 = typ(ed2, "t");
    assert_eq!(ed2.window().point, 8);
    ed2 = typ(ed2, "e");
    assert_eq!(ed2.window().point, 5);
    ed2 = typ(ed2, "s");
    assert_eq!(
        ed2.window().point,
        5,
        "Extending 'te' to 'tes' jumped backwards unexpectedly"
    );
    ed2 = typ(ed2, "t");
    assert_eq!(
        ed2.window().point,
        5,
        "Extending 'tes' to 'test' jumped backwards unexpectedly"
    );
}

#[test]
fn isearch_backward_repeat_ctrl_r_navigates_and_wraps() {
    let isearch_backward = find("isearch-backward").unwrap();

    // Text: "test alpha test beta test"
    // Offsets:
    // 0..4:   "test"
    // 11..15: "test"
    // 21..25: "test"
    let mut ed = typ(Editor::default(), "test alpha test beta test");
    assert_eq!(ed.buffer().text().total_bytes(), 25);
    ed = ed.move_point(25);

    let (after_start, _) = isearch_backward(ed, Vec::new());
    ed = after_start;
    assert!(matches!(ed.mode(), Mode::Isearch(_)));

    // Type "test" -> backward search finds last occurrence at 21..25
    ed = typ(ed, "test");
    assert_eq!(ed.window().point, 21, "First match should be at offset 21");

    // Press C-r to navigate to previous occurrence (11..15)
    ed = keys(ed, "C-r");
    assert_eq!(
        ed.window().point,
        11,
        "Repeat C-r must move to previous match at offset 11"
    );

    // Press C-r to navigate to first occurrence (0..4)
    ed = keys(ed, "C-r");
    assert_eq!(
        ed.window().point,
        0,
        "Repeat C-r must move to first match at offset 0"
    );

    // Press C-r at buffer start -> wraps around to last match at 21
    ed = keys(ed, "C-r");
    assert_eq!(
        ed.window().point,
        21,
        "C-r at buffer boundary must wrap around to last match at offset 21"
    );
    assert!(
        ed.message().contains("Wrapped"),
        "Message must indicate wrapped search: {}",
        ed.message()
    );

    // Reverse direction with C-s -> finds next match forward (wrap from 21 back to 0)
    ed = keys(ed, "C-s");
    assert_eq!(
        ed.window().point,
        25,
        "C-s from 21 should re-anchor to end of current match (25)"
    );
    ed = keys(ed, "C-s");
    assert_eq!(
        ed.window().point,
        4,
        "C-s from 25 must wrap forward to end of first match (4)"
    );
}

#[test]
fn find_forward_out_of_bounds_from_does_not_panic() {
    let t = crate::Doc::from_bytes(b"hello");
    let pat = crate::search::Pattern::regex("^h").unwrap();
    // from is far beyond text length and initial gap buffer capacity
    let res = crate::search::find_forward(&t, &pat, 100_000, false);
    assert_eq!(res, None);

    let pat_lit = crate::search::Pattern::literal("h");
    let res_lit = crate::search::find_forward(&t, &pat_lit, 100_000, false);
    assert_eq!(res_lit, None);

    let res_bkwd = crate::search::find_backward(&t, &pat, 100_000, false);
    assert_eq!(res_bkwd, Some((0, 1)));
}
