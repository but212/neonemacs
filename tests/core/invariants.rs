//! Core invariants and anchor preservation tests (I-01).

use neonemacs::core::Doc;
use neonemacs::core::Edit;
use neonemacs::core::Editor;
use neonemacs::core::Eol;
use neonemacs::core::effect::{Effect, Event, ReadTarget};
use neonemacs::core::{
    Backing, Code, DiskCheckpoint, DiskState, FilePath, Key, KeySeq, Mode, ReadOutcome,
    parse_key_seq, step,
};
use neonemacs_syntax::{LexState, SyntaxDef};

fn file_backing(ed: &Editor, name: &str) -> (FilePath, Backing) {
    let path = ed.resolve_path(name);
    let backing = Backing::File {
        path: path.clone(),
        disk: DiskState::Unknown,
    };
    (path, backing)
}

#[test]
fn detached_buffer_updates_preserve_pool_path_uniqueness() {
    let ed = Editor::default();
    let (_, backing) = file_backing(&ed, "f.txt");
    let (ed, owner) = ed.add_buffer("f.txt", Doc::from_bytes(b"original"), backing.clone());
    let (ed, other) = ed.add_buffer("other", Doc::default(), Backing::None);
    let pool = ed.buffers().clone().with_buffer(other, |b| {
        b.replace_from_disk(Doc::from_bytes(b"new"), backing, Eol::Crlf)
    });
    assert_eq!(pool.get_by_id(other), ed.buffer_by_id(other));
    assert_eq!(pool.get_by_id(owner), ed.buffer_by_id(owner));

    let pool = pool.with_buffer(owner, |b| {
        let backing = b.backing().clone();
        b.replace_from_disk(Doc::from_bytes(b"new"), backing, Eol::Crlf)
    });
    assert_eq!(pool.get_by_id(owner).text(), &Doc::from_bytes(b"new"));
    assert_eq!(pool.get_by_id(owner).eol(), Eol::Crlf);
}

#[test]
fn revert_reply_installs_text_and_eol_together_on_a_live_buffer() {
    let ed = Editor::default();
    let (path, backing) = file_backing(&ed, "f.txt");
    let (ed, id) = ed.add_buffer("f.txt", Doc::from_bytes(b"old\n"), backing.clone());
    let ed = ed.switch_to(id).insert_at(0, b"dirty ").boundary();
    assert!(ed.buffer().modified());
    assert!(!ed.buffer().undo().groups().is_empty());

    let before = ed.buffer().clone();
    let ed = ed.with_current_buffer(|b| {
        b.replace_from_disk(Doc::from_bytes(b"new\n"), backing, Eol::Crlf)
    });
    assert_eq!(ed.buffer(), &before);

    let checkpoint = DiskCheckpoint {
        mtime: std::time::Duration::from_secs(1),
        size: 5,
    };
    let (ed, effects) = step(
        ed,
        Event::FileRead {
            target: ReadTarget::Revert(id),
            path: path.clone(),
            result: Ok(ReadOutcome::Loaded {
                doc: Doc::from_bytes(b"new\n"),
                checkpoint: Some(checkpoint),
                eol: Some(Eol::Crlf),
            }),
        },
    );
    assert!(effects.is_empty());
    assert_eq!(
        ed.buffer().backing(),
        &Backing::File {
            path,
            disk: DiskState::Known(checkpoint)
        }
    );
    assert_eq!(ed.buffer().text(), &Doc::from_bytes(b"new\n"));
    assert_eq!(ed.buffer().eol(), Eol::Crlf);
    assert!(!ed.buffer().modified());
    assert_eq!(ed.buffer().undo().groups().len(), 2);
}

#[test]
fn whole_snapshot_can_replace_an_unbacked_read_only_buffer() {
    let (ed, id) = Editor::default().add_buffer("preview", Doc::default(), Backing::None);
    let ed = ed.switch_to(id).insert_at(0, b"long preview").boundary();
    let ed = ed.with_current_buffer(|b| b.set_view_only(true));
    assert!(!ed.buffer().undo().groups().is_empty());

    let doc = Doc::from_bytes(b"x\n");
    let ed = ed.replace_buffer_snapshot(id, doc.clone(), Eol::Crlf);
    assert_eq!(ed.window().buffer, id);
    assert_eq!(ed.window().point, 2);
    assert_eq!(ed.buffer().text(), &doc);
    assert_eq!(ed.buffer().eol(), Eol::Crlf);
    assert_eq!(ed.buffer().backing(), &Backing::None);
    assert!(ed.buffer().view_only());
    assert!(ed.buffer().modified());
    assert_eq!(ed.buffer().undo().groups().len(), 2);
}

#[test]
fn changed_file_snapshot_requires_quit_confirmation() {
    let ed = Editor::default();
    let (_, backing) = file_backing(&ed, "f.txt");
    let doc = Doc::from_bytes(b"old\n");
    let (ed, id) = ed.add_buffer("f.txt", doc.clone(), backing.clone());
    let ed = ed.switch_to(id);
    let eol = ed.buffer().eol();
    let unchanged = ed.clone().replace_buffer_snapshot(id, doc.clone(), eol);
    assert!(!unchanged.buffer().modified());

    for (doc, eol) in [(Doc::from_bytes(b"new\n"), eol), (doc, eol.toggled())] {
        let ed = ed.clone().replace_buffer_snapshot(id, doc, eol);
        assert!(ed.buffer().modified());
        assert_eq!(ed.buffer().backing(), &backing);
        let (ed, effects) = step(ed, Event::Run("save-buffers-kill-emacs".into()));
        assert!(effects.is_empty());
        assert!(matches!(ed.mode(), Mode::Confirm { .. }));
    }
}

#[test]
fn cached_syntax_start_state_requires_a_matching_definition() {
    let syntax = SyntaxDef::new(
        "test",
        vec!["test".into()],
        vec![],
        None,
        vec![],
        vec![],
        false,
    )
    .with_block_comment("/*", "*/", false)
    .unwrap();
    let ed = Editor::default();
    let buffer = ed
        .buffer()
        .clone()
        .with_text(Doc::from_bytes(b"/*\ncomment"))
        .ensure_syntax_cache(&syntax, 1);
    assert_eq!(
        buffer.syntax_start_state(&syntax, 0),
        Some(LexState::Normal)
    );
    assert!(matches!(
        buffer.syntax_start_state(&syntax, 1),
        Some(LexState::BlockComment { .. })
    ));
    let other = syntax
        .clone()
        .with_block_comment("(*", "*)", false)
        .unwrap();
    assert_eq!(buffer.syntax_start_state(&other, 1), None);
    assert_eq!(
        buffer.clear_syntax_cache().syntax_start_state(&syntax, 1),
        None
    );
}

#[test]
fn key_sequence_variants_are_public() {
    assert_eq!(parse_key_seq("C-f"), Ok(KeySeq::single(Key::ctrl('f'))));
    assert_eq!(
        parse_key_seq("C-x C-f"),
        Ok(KeySeq::from_keys(vec![Key::ctrl('x'), Key::ctrl('f')]).unwrap())
    );
}

#[test]
fn prompt_echo_ownership_invariants() {
    // 1. Matching echo text alone does not imply ownership.
    let (ed, _) = step(Editor::default(), Event::Run("find-file".into()));
    let echo = ed.message().to_owned();
    let ed = ed.set_message(echo);
    let Mode::Prompt(prompt) = ed.mode() else {
        panic!("find-file should open a prompt");
    };
    assert!(prompt.matches_echo(ed.message()));
    assert!(!prompt.matches_echo("unrelated notice"));
    assert!(ed.echoed_prompt().is_none());

    // 2. Setting the echo then installing a different prompt shows its cursor;
    //    re-installing the same prompt with an echo does not grant ownership.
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

    // 3. Reapplying prompt mode preserves ownership, but switching to another prompt drops it.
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

fn editor_with_xy_kill_ring() -> Editor {
    Editor::default().with_kill_ring(|ring| {
        ring.push(Doc::from_bytes(b"X"), 2)
            .push(Doc::from_bytes(b"Y"), 2)
    })
}

#[test]
fn yank_pop_is_invalidated_when_buffer_changes() {
    // 1. Replacing selected text with different content invalidates yank-pop.
    let (ed, _) = step(editor_with_xy_kill_ring(), Event::Run("yank".into()));
    assert_eq!(ed.buffer().text(), &Doc::from_bytes(b"Y"));
    let ring = ed.kill_ring().clone();
    let replacement = Doc::from_bytes(b"abc");
    let ed = ed.with_current_buffer(|b| b.with_text(replacement.clone()));
    let (ed, _) = step(ed, Event::Run("yank-pop".into()));
    assert_eq!(ed.buffer().text(), &replacement);
    assert_eq!(ed.kill_ring(), &ring);

    // 2. mark_clean preserves yank-pop, whereas with_text of the same shared root invalidates it.
    let (ed, _) = step(editor_with_xy_kill_ring(), Event::Run("yank".into()));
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

    // 3. Replacing from a branched snapshot invalidates yank-pop.
    let ed = editor_with_xy_kill_ring();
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

    // 4. Installing an independently edited snapshot invalidates yank-pop even with shared root.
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
fn replacing_shell_output_cancels_active_search_or_replace() {
    let setup_shell = || {
        let (ed, _) = step(Editor::default(), Event::ShellDone(Ok("a\nold".into())));
        let id = ed
            .buffers()
            .find_named("*Shell Command Output*")
            .unwrap()
            .id();
        ed.switch_to(id)
    };

    // 1. query-replace
    let (mut ed, _) = step(setup_shell(), Event::Run("query-replace".into()));
    for code in [Code::Char('a'), Code::Enter, Code::Char('x'), Code::Enter] {
        (ed, _) = step(ed, Event::Key(Key::plain(code)));
    }
    assert!(matches!(ed.mode(), Mode::QueryReplace(_)));

    let (ed, _) = step(ed, Event::ShellDone(Ok("b\nnew".into())));
    assert_eq!(ed.mode(), &Mode::normal());
    let (ed, _) = step(ed, Event::Key(Key::plain(Code::Char('y'))));
    assert_eq!(ed.buffer().text(), &Doc::from_bytes(b"by\nnew"));

    // 2. isearch-forward
    let (ed, _) = step(setup_shell(), Event::Run("isearch-forward".into()));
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
    assert_eq!(ed.buffer().undo().groups().len(), 4);

    let ed = ed.with_current_buffer(|b| b.close_undo(4));
    assert!(
        ed.buffer()
            .undo()
            .groups()
            .iter()
            .filter(|g| !g.is_evicted())
            .count()
            <= 4
    );
    let (ed, _) = step(ed, Event::Run("undo".into()));
    assert_eq!(ed.buffer().text(), &Doc::from_bytes(b"ab"));
}

#[test]
fn with_text_clears_stale_undo() {
    let ed = Editor::default();
    let initial_text = Doc::from_bytes(b"line 1\nline 2\nline 3\n");
    let (ed, id) = ed.add_buffer("test", initial_text, Backing::None);

    let ed = ed.switch_to(id);
    let (ed, _) = ed.apply(Edit::insert(2, b"c".as_slice()));

    let replaced = ed.with_buffer(id, |b| {
        b.with_text(Doc::from_bytes(b"PRE_LINE\nline 1\nline 2\nline 3\n"))
            .set_eol(Eol::Lf)
    });
    let buf = replaced.buffer_by_id(id);
    assert_eq!(buf.undo().groups().len(), 2);

    let (undone_ed, fx) = step(replaced, Event::Run("undo".to_owned()));
    assert_eq!(
        undone_ed.buffer_by_id(id).text(),
        &Doc::from_bytes(b"licne 1\nline 2\nline 3\n")
    );
    assert_eq!(fx, [] as [Effect; 0]);
}
