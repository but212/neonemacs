//! Core invariants and anchor preservation tests (I-01).

use neonemacs::core::Config;
use neonemacs::core::Doc;
use neonemacs::core::Edit;
use neonemacs::core::Editor;
use neonemacs::core::Eol;
use neonemacs::core::effect::Event;
use neonemacs::core::{Code, Key, KeySeq, Mode, parse_key_seq, step, switch_to};

#[test]
fn key_sequence_variants_are_public() {
    assert_eq!(parse_key_seq("C-f"), Ok(KeySeq::Single(Key::ctrl('f'))));
    assert_eq!(parse_key_seq("C-x C-f"), Ok(KeySeq::CtlX(Key::ctrl('f'))));
}

#[test]
fn prompt_echo_text_matching_does_not_imply_ownership() {
    let (ed, _) = step(Editor::default(), Event::Run("find-file".into()));
    let echo = ed.message().to_owned();
    let ed = ed.set_message(echo);
    let Mode::Prompt(prompt) = ed.mode() else {
        panic!("find-file should open a prompt");
    };
    assert!(prompt.matches_echo(ed.message()));
    assert!(!prompt.matches_echo("unrelated notice"));
    assert!(ed.echoed_prompt().is_none());
}

#[test]
fn setting_the_echo_then_installing_a_different_prompt_shows_its_cursor() {
    let (ed, _) = step(Editor::default(), Event::Run("find-file".into()));
    let Mode::Prompt(mut prompt) = ed.mode().clone() else {
        panic!("find-file should open a prompt");
    };
    prompt.before.push('x');
    let echo = prompt.echo();
    let ed = ed.set_message(echo).set_mode(Mode::Prompt(prompt.clone()));
    assert_eq!(ed.echoed_prompt(), Some(&prompt));

    let ed = ed.set_message(prompt.echo()).set_mode(Mode::Prompt(prompt));
    assert!(ed.echoed_prompt().is_none());
}

#[test]
fn reapplying_prompt_mode_preserves_but_does_not_grant_echo_ownership() {
    let (ed, _) = step(Editor::default(), Event::Run("find-file".into()));
    let mode = ed.mode().clone();
    let ed = ed.set_mode(mode.clone());
    assert!(ed.echoed_prompt().is_some());

    let Mode::Prompt(mut different_prompt) = mode.clone() else {
        panic!("find-file should open a prompt");
    };
    different_prompt.before.push('x');
    let ed = ed.set_mode(Mode::Prompt(different_prompt));
    assert!(ed.echoed_prompt().is_none());

    let ed = ed.set_mode(mode);
    assert!(ed.echoed_prompt().is_none());
}

#[test]
fn replacing_selected_text_invalidates_the_previous_yank() {
    let ed = Editor::default().with_kill_ring(|ring| {
        ring.push(Doc::from_bytes(b"X"), 2)
            .push(Doc::from_bytes(b"Y"), 2)
    });
    let (ed, _) = step(ed, Event::Run("yank".into()));
    assert_eq!(ed.buffer().text(), &Doc::from_bytes(b"Y"));
    let ring = ed.kill_ring().clone();
    let replacement = Doc::from_bytes(b"abc");
    let ed = ed.with_current_buffer(|b| b.with_text(replacement.clone()));
    let (ed, _) = step(ed, Event::Run("yank-pop".into()));
    assert_eq!(ed.buffer().text(), &replacement);
    assert_eq!(ed.kill_ring(), &ring);
}

#[test]
fn replacing_selected_text_with_its_shared_root_invalidates_the_previous_yank() {
    let ed = Editor::default().with_kill_ring(|ring| {
        ring.push(Doc::from_bytes(b"X"), 2)
            .push(Doc::from_bytes(b"Y"), 2)
    });
    let (ed, _) = step(ed, Event::Run("yank".into()));
    let replacement = ed.buffer().text().clone();
    assert_eq!(replacement, Doc::from_bytes(b"Y"));
    let ring = ed.kill_ring().clone();

    let clean = ed.clone().with_current_buffer(|b| b.mark_clean());
    let (clean, _) = step(clean, Event::Run("yank-pop".into()));
    assert_eq!(clean.buffer().text(), &Doc::from_bytes(b"X"));

    let ed = ed.with_current_buffer(|b| b.with_text(replacement.clone()));
    let (ed, _) = step(ed, Event::Run("yank-pop".into()));
    assert_eq!(ed.buffer().text(), &replacement);
    assert_eq!(ed.kill_ring(), &ring);
}

#[test]
fn replacing_selected_text_from_a_branched_snapshot_invalidates_the_previous_yank() {
    let ed = Editor::default().with_kill_ring(|ring| {
        ring.push(Doc::from_bytes(b"X"), 2)
            .push(Doc::from_bytes(b"Y"), 2)
    });
    let snapshot = ed.buffer().clone();
    let ed = ed.with_current_buffer(|b| b.with_text(Doc::default()));
    let (ed, _) = step(ed, Event::Run("yank".into()));
    let replacement = ed.buffer().text().clone();
    assert_eq!(replacement, Doc::from_bytes(b"Y"));
    let ring = ed.kill_ring().clone();

    let ed = ed.with_current_buffer(|_| snapshot.with_text(replacement.clone()));
    let (ed, _) = step(ed, Event::Run("yank-pop".into()));
    assert_eq!(ed.buffer().text(), &replacement);
    assert_eq!(ed.kill_ring(), &ring);
}

#[test]
fn installing_an_independently_edited_snapshot_invalidates_yank_even_with_shared_root() {
    let y = Doc::from_bytes(b"Y");
    let ed = Editor::default()
        .with_kill_ring(|ring| ring.push(Doc::from_bytes(b"X"), 2).push(y.clone(), 2));
    let (edited, _) = ed.clone().apply(Edit::replace(0, 0, y));
    let (yanked, _) = step(ed, Event::Run("yank".into()));
    assert!(yanked.buffer().text().has_same_root(edited.buffer().text()));
    let ring = yanked.kill_ring().clone();

    let swapped = yanked.with_current_buffer(|_| edited.buffer().clone());
    let (swapped, _) = step(swapped, Event::Run("yank-pop".into()));
    assert_eq!(swapped.buffer().text(), edited.buffer().text());
    assert_eq!(swapped.kill_ring(), &ring);
}

#[test]
fn installing_a_snapshot_restarts_undo_at_its_newest_group() {
    let ed = Editor::default();
    let (current, _) = ed.clone().apply(Edit::insert(0, b"a".as_slice()));
    let (current, _) = current.boundary().apply(Edit::insert(1, b"z".as_slice()));
    let (current, _) = step(current, Event::Run("undo".into()));
    assert_eq!(current.buffer().text(), &Doc::from_bytes(b"a"));

    let (branch, _) = ed.apply(Edit::insert(0, b"b".as_slice()));
    let (branch, _) = branch.boundary().apply(Edit::insert(1, b"c".as_slice()));
    let swapped = current.with_current_buffer(|_| branch.buffer().clone());
    let (swapped, _) = step(swapped, Event::Run("undo".into()));
    assert_eq!(swapped.buffer().text(), &Doc::from_bytes(b"b"));
}

#[test]
fn replacing_shell_output_cancels_query_replace() {
    let shell_done = |output: &str| Event::ShellDone(Ok(output.to_owned()));
    let (ed, _) = step(Editor::default(), shell_done("a\nold"));
    let id = ed
        .buffers()
        .find_named("*Shell Command Output*")
        .unwrap()
        .id();
    let (mut ed, _) = step(switch_to(ed, id), Event::Run("query-replace".into()));
    for code in [Code::Char('a'), Code::Enter, Code::Char('x'), Code::Enter] {
        (ed, _) = step(ed, Event::Key(Key::plain(code)));
    }
    assert!(matches!(ed.mode(), Mode::QueryReplace(_)));

    let (ed, _) = step(ed, shell_done("b\nnew"));
    assert_eq!(ed.mode(), &Mode::normal());
    let (ed, _) = step(ed, Event::Key(Key::plain(Code::Char('y'))));
    assert_eq!(ed.buffer().text(), &Doc::from_bytes(b"by\nnew"));
}

#[test]
fn replacing_shell_output_cancels_incremental_search() {
    let (ed, _) = step(Editor::default(), Event::ShellDone(Ok("a\nold".into())));
    let id = ed
        .buffers()
        .find_named("*Shell Command Output*")
        .unwrap()
        .id();
    let (ed, _) = step(switch_to(ed, id), Event::Run("isearch-forward".into()));
    let (ed, _) = step(ed, Event::Key(Key::plain(Code::Char('a'))));
    let Mode::Isearch(search) = ed.mode() else {
        panic!("incremental search should be active");
    };
    assert_eq!(search.found(), Some((0, 1)));

    let (ed, _) = step(ed, Event::ShellDone(Ok("b\nnew".into())));
    assert_eq!(ed.mode(), &Mode::normal());
    assert_eq!(ed.buffer().text(), &Doc::from_bytes(b"b\nnew"));
    assert_eq!(ed.window().point, 1);
}

#[test]
fn trimming_old_undo_groups_preserves_the_next_undo_target() {
    let mut ed = Editor::default();
    for (i, byte) in b"abcd".iter().enumerate() {
        (ed, _) = ed.apply(Edit::insert(i, [*byte].as_slice()));
        ed = ed.boundary();
    }
    let (ed, _) = step(ed, Event::Run("undo".into()));
    assert_eq!(ed.buffer().text(), &Doc::from_bytes(b"abc"));
    assert_eq!(ed.buffer().undo().groups().len(), 5);

    let ed = ed.with_current_buffer(|b| b.close_undo(4));
    assert_eq!(ed.buffer().undo().groups().len(), 4);
    let (ed, _) = step(ed, Event::Run("undo".into()));
    assert_eq!(ed.buffer().text(), &Doc::from_bytes(b"ab"));
}

#[test]
fn with_text_clears_stale_undo() {
    let ed = Editor::new(Config::default());
    let initial_text = Doc::from_bytes(b"line 1\nline 2\nline 3\n");
    let (ed, id) = ed.add_buffer("test", initial_text, neonemacs::core::Backing::None);

    let ed = neonemacs::core::switch_to(ed, id);
    let (ed, _) = ed.apply(Edit::insert(2, b"c".as_slice()));

    let replaced = ed.with_buffer(id, |b| {
        b.with_text(Doc::from_bytes(b"PRE_LINE\nline 1\nline 2\nline 3\n"))
            .set_eol(Eol::Lf)
    });
    let buf = replaced.buffer_by_id(id);

    assert_eq!(buf.undo().groups(), []);

    let (switched_ed, fx) = replaced.undo(Vec::new());
    assert_eq!(switched_ed.message(), "No further undo information");
    assert_eq!(fx, [] as [neonemacs::core::effect::Effect; 0]);
}
