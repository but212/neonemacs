pub(super) fn script(lua: &mlua::Lua, ed: Editor, src: &str) -> (Editor, mlua::Result<()>) {
    shell_run_source(ed, lua, "=test", src, &RecoveryPolicy::Disabled)
}

pub(crate) fn bootstrapped() -> (mlua::Lua, Editor) {
    let lua = new_state().unwrap();
    let ed = bootstrap(Editor::default(), &lua, &RecoveryPolicy::Disabled);
    (lua, ed)
}

pub(super) fn perform_event(ed: Editor, lua: Option<&mlua::Lua>, ev: Event) -> Editor {
    let (ed, fx) = step(ed, ev);
    perform_all(ed, lua, fx, &RecoveryPolicy::Disabled)
}
use mlua::Table;

use crate::core::effect::Event;
use crate::core::{
    Backing, Buffer, Config, Doc, DocBuilder, Setting, Value, Window, doc_range_bytes, step,
};
use crate::shell::{perform_all, run_source as shell_run_source};

use super::*;

#[test]
fn mutate_editor_preserves_cell_on_error() {
    let lua = new_state().unwrap();
    let ed = Editor::new(Config::default());
    let (ed, res) = script(&lua, ed, r#"bind("C-", "invalid-key")"#);
    assert!(res.is_err());
    assert_eq!(ed.config().metrics().tab.get(), 8);
}

#[test]
fn string_reads_release_app_data_before_lua_gc() {
    use std::{cell::Cell, rc::Rc};

    let payload = "a".repeat(1 << 20);
    let config = Config::default()
        .set(Setting::ShellFileName, Value::Str(payload.clone()))
        .unwrap();
    let ed = Editor::new(config)
        .with_current_buffer(|b| b.with_text(Doc::from_bytes(payload.as_bytes())));

    for read in ["buffer.text()", r#"get("shell-file-name")"#] {
        let lua = new_state().unwrap();
        let attempts = Rc::new(Cell::new(0));
        let rejected = Rc::new(Cell::new(0));
        let (calls, failures) = (Rc::clone(&attempts), Rc::clone(&rejected));
        let mt = lua.create_table().unwrap();
        mt.set(
            "__gc",
            lua.create_function(move |lua, _: Table| {
                calls.set(calls.get() + 1);
                if lua.try_set_app_data(true).is_err() {
                    failures.set(failures.get() + 1);
                }
                Ok(())
            })
            .unwrap(),
        )
        .unwrap();
        // Only the host installs finalizers. Queue them before the string allocations.
        let prepare = lua
            .create_function(move |lua, ()| {
                lua.gc_collect()?;
                lua.gc_stop();
                for _ in 0..5000 {
                    lua.create_table()?.set_metatable(Some(mt.clone()))?;
                }
                lua.gc_restart();
                Ok(())
            })
            .unwrap();
        lua.globals().set("prepare_gc", prepare).unwrap();
        let source = format!("prepare_gc(); for i = 1, 10 do assert(#{read} == 2^20) end");
        script(&lua, ed.clone(), &source).1.unwrap();
        assert!(attempts.get() > 0, "no finalizers ran for {read}");
        assert_eq!(rejected.get(), 0, "borrow held during {read}");
    }
}

#[test]
fn config_path_follows_xdg_then_home() {
    use crate::shell::xdg_path;
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};

    assert_eq!(
        xdg_path(
            Some(OsStr::new("/x")),
            Some(Path::new("/h")),
            &[".config"],
            "init.lua"
        ),
        Some(PathBuf::from("/x/neonemacs/init.lua"))
    );
    assert_eq!(
        xdg_path(
            Some(OsStr::new("")),
            Some(Path::new("/h")),
            &[".config"],
            "init.lua"
        ),
        Some(Path::new("/h/.config/neonemacs/init.lua").to_path_buf())
    );
    assert_eq!(xdg_path(None, None, &[".config"], "init.lua"), None);
}

#[test]
fn only_the_allowed_libraries_are_reachable() {
    // I-36
    let lua = new_state().unwrap();
    let g = lua.globals();
    for name in [
        "io",
        "os",
        "package",
        "coroutine",
        "debug",
        "dofile",
        "loadfile",
        "load",
        "print",
        "warn",
        "collectgarbage",
        "require",
    ] {
        assert!(
            g.get::<mlua::Value>(name).unwrap().is_nil(),
            "{name} must not be reachable"
        );
    }
    for name in ["string", "table", "math", "utf8"] {
        assert!(g.get::<Table>(name).is_ok(), "{name} must be available");
    }
    let (_, res) = shell_run_source(
        Editor::new(Config::default()),
        &lua,
        "=t",
        r#"
        assert(("x"):upper() == "X")
        assert(load == nil and print == nil and warn == nil and collectgarbage == nil)
        "#,
        &RecoveryPolicy::Disabled,
    );
    assert!(res.is_ok());
}

#[test]
fn an_error_names_its_chunk_and_line() {
    // I-35
    let lua = new_state().unwrap();
    let ed = Editor::new(Config::default());
    let (_, res) = shell_run_source(
        ed,
        &lua,
        "=init.lua",
        "local x = 1\nerror('boom')",
        &RecoveryPolicy::Disabled,
    );
    let text = res.unwrap_err().to_string();
    assert!(text.contains("init.lua:2:"), "{text}");
    let (_, res) = shell_run_source(
        Editor::new(Config::default()),
        &lua,
        "=init.lua",
        "x = = 1",
        &RecoveryPolicy::Disabled,
    );
    let text = res.unwrap_err().to_string();
    assert!(text.contains("init.lua:1:"), "{text}");
}

// -----------------------------------------------------------------------------
// Bundled text.lua command integration tests (§6)
// -----------------------------------------------------------------------------

#[test]
fn word_and_comment_commands_preserve_raw_non_utf8_bytes() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );
    let ed = ed.with_current_buffer(|b| {
        b.set_name("test.rs")
            .with_text(Doc::from_bytes(b"hello\nworld \xff tail\n"))
    });

    // M-f from pos 0
    let ed = ed.with_window(|w| Window { point: 0, ..w });
    let (ed, fx) = step(ed, Event::Run("forward-word".to_owned()));
    let ed = perform_all(ed, Some(&lua), fx, &RecoveryPolicy::Disabled);
    assert!(ed.message().is_empty(), "M-f failed: {}", ed.message());
    assert_eq!(ed.window().point, 5);

    // M-f again: moves past 'world'
    let (ed, fx) = step(ed, Event::Run("forward-word".to_owned()));
    let ed = perform_all(ed, Some(&lua), fx, &RecoveryPolicy::Disabled);
    assert!(ed.message().is_empty(), "M-f 2 failed: {}", ed.message());
    assert_eq!(ed.window().point, 11);

    // M-f past \xff to 'tail'
    let (ed, fx) = step(ed, Event::Run("forward-word".to_owned()));
    let ed = perform_all(ed, Some(&lua), fx, &RecoveryPolicy::Disabled);
    assert!(ed.message().is_empty(), "M-f 3 failed: {}", ed.message());

    // comment-dwim on the line containing \xff
    let ed = ed.with_window(|w| Window { point: 13, ..w });
    let (ed, fx) = step(ed, Event::Run("comment-dwim".to_owned()));
    let ed = perform_all(ed, Some(&lua), fx, &RecoveryPolicy::Disabled);
    assert!(
        ed.message().is_empty(),
        "comment-dwim failed: {}",
        ed.message()
    );
    assert!(
        doc_range_bytes(ed.buffer().text(), 0..ed.buffer().text().total_bytes()).contains(&0xff),
        "Raw byte 0xff was lost or corrupted!"
    );
}

#[test]
fn text_fill_paragraph_in_lua() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );
    let (ed, id) = ed.add_buffer(
        "test",
        Doc::from_bytes(b"  hello world foo bar"),
        Backing::None,
    );
    let ed = ed.with_window(|w| Window {
        buffer: id,
        point: 0,
        ..w
    });
    let cfg = ed
        .config()
        .clone()
        .set(Setting::FillColumn, Value::Int(12))
        .unwrap();
    let ed = ed.set_config(cfg);

    let (ed, res) = script(&lua, ed, r#"run("fill-paragraph")"#);
    res.unwrap();
    assert_eq!(
        *ed.buffer().text(),
        Doc::from_bytes(b"  hello\n  world foo\n  bar")
    );
}

#[test]
fn text_word_and_buffer_motion() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );
    let (ed, id) = ed.add_buffer("test", Doc::from_bytes(b"hello world neon"), Backing::None);
    let ed = ed.with_window(|w| Window {
        buffer: id,
        point: 0,
        ..w
    });

    // forward-word: 0 -> 5 ("hello"), then 5 -> 11 ("world")
    let (ed, res) = script(&lua, ed, r#"run("forward-word")"#);
    res.unwrap();
    assert_eq!(ed.window().point, 5);

    let (ed, res) = script(&lua, ed, r#"run("forward-word")"#);
    res.unwrap();
    assert_eq!(ed.window().point, 11);

    // backward-word: 11 -> 6 (start of "world")
    let (ed, res) = script(&lua, ed, r#"run("backward-word")"#);
    res.unwrap();
    assert_eq!(ed.window().point, 6);

    // end-of-buffer & beginning-of-buffer
    let (ed, res) = script(&lua, ed, r#"run("end-of-buffer")"#);
    res.unwrap();
    assert_eq!(ed.window().point, 16);

    let (ed, res) = script(&lua, ed, r#"run("beginning-of-buffer")"#);
    res.unwrap();
    assert_eq!(ed.window().point, 0);
}

#[test]
fn text_word_motion_stops_at_cjk_punctuation_and_symbols() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );
    let text = "안녕，세계！※★끝";
    let (ed, id) = ed.add_buffer("test", Doc::from_bytes(text.as_bytes()), Backing::None);
    let ed = ed.with_window(|w| Window {
        buffer: id,
        point: 0,
        ..w
    });

    let (ed, res) = script(&lua, ed, r#"run("forward-word")"#);
    res.unwrap();
    assert_eq!(ed.window().point, "안녕".len());

    let (ed, res) = script(&lua, ed, r#"run("forward-word")"#);
    res.unwrap();
    assert_eq!(ed.window().point, "안녕，세계".len());

    let (ed, res) = script(&lua, ed, r#"run("backward-word")"#);
    res.unwrap();
    assert_eq!(ed.window().point, "안녕，".len());

    let (ed, res) = script(&lua, ed, r#"run("end-of-buffer"); run("backward-word")"#);
    res.unwrap();
    assert_eq!(ed.window().point, "안녕，세계！※★".len());
}

#[test]
fn text_kill_word_and_backward() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );

    let (ed, id) = ed.add_buffer(
        "test_kill",
        Doc::from_bytes(b"hello world and neon"),
        Backing::None,
    );
    let ed = ed.with_window(|w| Window {
        buffer: id,
        point: 0,
        ..w
    });

    // kill-word from point 0
    let (ed, res) = script(&lua, ed, r#"run("kill-word")"#);
    res.unwrap();
    assert_eq!(*ed.buffer().text(), Doc::from_bytes(b" world and neon"));
    assert_eq!(ed.window().point, 0);

    // move to end and backward-kill-word
    let len = ed.buffer().text().total_bytes();
    let ed = ed.move_point(len);
    let (ed, res) = script(&lua, ed, r#"run("backward-kill-word")"#);
    res.unwrap();
    assert_eq!(*ed.buffer().text(), Doc::from_bytes(b" world and "));
    assert_eq!(ed.window().point, ed.buffer().text().total_bytes());
}

#[test]
fn text_word_backward_stops_at_line_start() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );
    let (ed, id) = ed.add_buffer(
        "test_multiline",
        Doc::from_bytes(b"hello\nworld"),
        Backing::None,
    );
    let ed = ed.with_window(|w| Window {
        buffer: id,
        point: 11, // at end of "world"
        ..w
    });

    // backward-word: 11 -> 6 (start of "world", must not merge with "hello")
    let (ed, res) = script(&lua, ed, r#"run("backward-word")"#);
    res.unwrap();
    assert_eq!(ed.window().point, 6);
}

#[test]
fn text_kill_word_backward_at_line_start() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );
    let (ed, id) = ed.add_buffer(
        "test_kill_multiline",
        Doc::from_bytes(b"hello\nworld"),
        Backing::None,
    );
    let ed = ed.with_window(|w| Window {
        buffer: id,
        point: 11, // at end of "world"
        ..w
    });

    // backward-kill-word: should kill only "world", leaving "hello\n"
    let (ed, res) = script(&lua, ed, r#"run("backward-kill-word")"#);
    res.unwrap();
    assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"hello\n"));
    assert_eq!(ed.window().point, 6);
}

#[test]
fn text_word_forward_across_empty_lines() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );
    let (ed, id) = ed.add_buffer(
        "test_empty_lines",
        Doc::from_bytes(b"hello\n\n\nworld"),
        Backing::None,
    );
    let ed = ed.with_window(|w| Window {
        buffer: id,
        point: 5, // at end of "hello"
        ..w
    });

    // forward-word: 5 -> 13 (end of "world")
    let (ed, res) = script(&lua, ed, r#"run("forward-word")"#);
    res.unwrap();
    assert_eq!(ed.window().point, 13);
}

#[test]
fn text_word_multibyte_backward_at_line_start() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );
    let text_bytes = "안녕\n세상".as_bytes();
    let len = text_bytes.len();
    let (ed, id) = ed.add_buffer("test_multibyte", Doc::from_bytes(text_bytes), Backing::None);
    let ed = ed.with_window(|w| Window {
        buffer: id,
        point: len, // at end of "세상"
        ..w
    });

    // backward-word: should stop at start of "세상" (after "안녕\n")
    let (ed, res) = script(&lua, ed, r#"run("backward-word")"#);
    res.unwrap();
    let start_of_sesang = "안녕\n".len();
    assert_eq!(ed.window().point, start_of_sesang);
}

#[test]
fn test_comment_dwim_integration() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );
    let (ed, id) = ed.add_buffer(
        "test.rs",
        Doc::from_bytes(b"    let x = 1;\n    let y = 2;"),
        Backing::None,
    );
    let ed = ed.with_window(|w| Window {
        buffer: id,
        point: 4,
        ..w
    });

    // Single line comment-dwim on indented line
    let (ed, res) = script(&lua, ed, r#"run("comment-dwim")"#);
    res.unwrap();
    assert_eq!(
        *ed.buffer().text(),
        Doc::from_bytes(b"    // let x = 1;\n    let y = 2;")
    );

    // Uncommenting single line with comment-dwim
    let (ed, res) = script(&lua, ed, r#"run("comment-dwim")"#);
    res.unwrap();
    assert_eq!(
        *ed.buffer().text(),
        Doc::from_bytes(b"    let x = 1;\n    let y = 2;")
    );

    // Region multi-line comment
    let ed = ed.with_current_buffer(|b| b.set_mark(Some(0)));
    let len = ed.buffer().text().total_bytes();
    let ed = ed.move_point(len);
    let (ed, res) = script(&lua, ed, r#"run("comment-dwim")"#);
    res.unwrap();
    assert_eq!(
        *ed.buffer().text(),
        Doc::from_bytes(b"    // let x = 1;\n    // let y = 2;")
    );

    // Region multi-line uncomment (re-activate mark after previous edit deactivated it)
    let ed = ed.with_current_buffer(|b| b.set_mark(Some(0)));
    let (ed, res) = script(&lua, ed, r#"run("comment-dwim")"#);
    res.unwrap();
    assert_eq!(
        *ed.buffer().text(),
        Doc::from_bytes(b"    let x = 1;\n    let y = 2;")
    );

    // Missing syntax error message
    let (ed, id2) = ed.add_buffer(
        "notes.md",
        Doc::from_bytes(b"plain markdown text"),
        Backing::None,
    );
    let ed = ed.with_window(|w| Window {
        buffer: id2,
        point: 0,
        ..w
    });
    let (ed, res) = script(&lua, ed, r#"run("comment-dwim")"#);
    res.unwrap();
    assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"plain markdown text"));
    assert_eq!(ed.message(), "No comment syntax defined for buffer");
}

#[test]
fn comment_dwim_preserves_remapped_mark_across_lines() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );
    let (ed, id) = ed.add_buffer(
        "test.rs",
        Doc::from_bytes(b"aaa\nbbb\nccc\n"),
        Backing::None,
    );
    let ed = ed.switch_to(id);
    // Point at 0, mark at 8 (start of "ccc\n")
    let ed = ed
        .move_point(0)
        .with_current_buffer(|b| b.set_mark(Some(8)));
    // Comment region over lines 1 and 2
    let (ed, res) = script(&lua, ed, r#"run("comment-dwim")"#);
    res.unwrap();
    // In Rust mode, "// " is prepended to line 1 and line 2 (+3 bytes each = +6 bytes before mark).
    // Mark should be automatically remapped to 8 + 6 = 14.
    assert_eq!(ed.buffer().mark(), Some(14));
}

#[test]
fn test_mark_whole_buffer() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );

    // Multi-line non-empty buffer
    let (ed, id) = ed.add_buffer(
        "test.txt",
        Doc::from_bytes(b"hello world\nline 2"),
        Backing::None,
    );
    let ed = ed.with_window(|w| Window {
        buffer: id,
        point: 5,
        ..w
    });

    let (ed, res) = script(&lua, ed, r#"run("mark-whole-buffer")"#);
    res.unwrap();
    assert_eq!(ed.window().point, 0);
    assert_eq!(ed.buffer().mark(), Some(18));
    assert_eq!(ed.message(), "Mark set");

    // Empty buffer
    let (ed, empty_id) = ed.add_buffer("empty.txt", Doc::from_bytes(b""), Backing::None);
    let ed = ed.with_window(|w| Window {
        buffer: empty_id,
        point: 0,
        ..w
    });
    let (ed, res) = script(&lua, ed, r#"run("mark-whole-buffer")"#);
    res.unwrap();
    assert_eq!(ed.window().point, 0);
    assert_eq!(ed.buffer().mark(), Some(0));
    assert_eq!(ed.message(), "Mark set");
}

#[test]
fn edit_after_yank_invalidates_yank_pop() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );
    let ed = ed.with_kill_ring(|kr| kr.push(Doc::from_bytes(b"hello"), 120));
    let (ed, fx) = step(ed, Event::Run("yank".to_owned()));
    let ed = perform_all(ed, Some(&lua), fx, &RecoveryPolicy::Disabled);

    // An edit after the yank means the yank is no longer the last command (I-24).
    let (ed, result) = script(&lua, ed, r#"buffer.replace(0, 0, "  ")"#);
    result.unwrap();
    let before = ed.buffer().text().clone();

    let (ed, fx) = step(ed, Event::Run("yank-pop".to_owned()));
    let ed = perform_all(ed, Some(&lua), fx, &RecoveryPolicy::Disabled);
    assert_eq!(*ed.buffer().text(), before);
    assert_eq!(ed.message(), "Previous command was not a yank");
}

#[test]
fn test_kill_line_lua_command() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );

    // 1. Mid-line kill and consecutive kills merge (I-07)
    let (ed, id) = ed.add_buffer("test.txt", Doc::from_bytes(b"one\ntwo"), Backing::None);
    let ed = ed.with_window(|w| Window {
        buffer: id,
        point: 0,
        ..w
    });

    // First kill-line: kills "one" up to newline
    let (ed, res) = script(&lua, ed, r#"run("kill-line")"#);
    res.unwrap();
    assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"\ntwo"));
    assert_eq!(ed.window().point, 0);

    // Second kill-line: kills "\n"
    let (ed, res) = script(&lua, ed, r#"run("kill-line")"#);
    res.unwrap();
    assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"two"));
    assert_eq!(ed.window().point, 0);

    // Consecutive kills must append into a single kill ring entry (I-07)
    assert_eq!(ed.kill_ring().entries(), &[Doc::from_bytes(b"one\n")]);

    // 2. View-only protection (I-05)
    let ed = ed.with_current_buffer(|b| b.set_view_only(true));
    let (ed, res) = script(&lua, ed, r#"run("kill-line")"#);
    res.unwrap();
    assert_eq!(ed.message(), "Buffer is read-only");
    assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"two"));
    assert_eq!(ed.kill_ring().entries(), &[Doc::from_bytes(b"one\n")]);

    // 3. Boundary & empty buffer
    let ed = ed.with_current_buffer(|b| b.set_view_only(false));
    let ed = ed.with_window(|w| Window { point: 9999, ..w });
    let (ed, res) = script(&lua, ed, r#"run("kill-line")"#);
    res.unwrap();
    assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"two"));
}

#[test]
fn test_exchange_point_and_mark_lua_command() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );

    // 1. Without mark set: reports message
    let (ed, id) = ed.add_buffer("test.txt", Doc::from_bytes(b"hello world"), Backing::None);
    let ed = ed.with_window(|w| Window {
        buffer: id,
        point: 0,
        ..w
    });
    let (ed, res) = script(&lua, ed, r#"run("exchange-point-and-mark")"#);
    res.unwrap();
    assert_eq!(ed.message(), "No mark set in this buffer");

    // 2. With active mark
    let (ed, res) = script(&lua, ed, "buffer.mark(5)");
    res.unwrap();
    assert!(ed.buffer().mark_active());
    let (ed, res) = script(&lua, ed, r#"run("exchange-point-and-mark")"#);
    res.unwrap();
    assert_eq!(ed.window().point, 5);
    assert_eq!(ed.buffer().mark(), Some(0));
    assert!(ed.buffer().mark_active());

    // 3. Inactive mark retention and reactivation (I-28)
    let ed = ed.with_current_buffer(Buffer::deactivate_mark);
    assert!(!ed.buffer().mark_active());
    assert_eq!(ed.buffer().mark(), Some(0));
    let (ed, res) = script(&lua, ed, r#"run("exchange-point-and-mark")"#);
    res.unwrap();
    assert_eq!(ed.window().point, 0);
    assert_eq!(ed.buffer().mark(), Some(5));
    assert!(ed.buffer().mark_active());
}

#[test]
fn infinite_loop_errors_cleanly_and_leaves_lua_usable() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );

    let (ed, res) = shell_run_source(
        ed,
        &lua,
        "=init.lua",
        "while true do end",
        &RecoveryPolicy::Disabled,
    );
    let err = res.expect_err("infinite loop must hit instruction limit");
    assert!(
        err.to_string().contains("instruction limit"),
        "unexpected error: {err}"
    );

    let (ed, res) = script(&lua, ed, r#"message("still-alive")"#);
    res.unwrap();
    assert_eq!(ed.message(), "still-alive");
}

#[test]
fn protected_calls_cannot_swallow_the_instruction_limit() {
    let lua = new_state().unwrap();
    let mut ed = Editor::new(Config::default());
    for source in [
        r#"
        local function spin() for _ = 1, 6000000 do end end
        for _ = 1, 3 do pcall(spin) end
        message("continued after timeout")
        "#,
        r#"
        local function spin() for _ = 1, 6000000 do end end
        pcall(function()
            xpcall(spin, function() message("handled timeout") end)
        end)
        message("continued after timeout")
        "#,
    ] {
        let (next, res) = script(&lua, ed, source);
        assert!(res.unwrap_err().to_string().contains("instruction limit"));
        assert_eq!(next.message(), "");
        ed = next;
    }

    let (_, res) = script(
        &lua,
        ed,
        r#"
        local ok, value, trailing = pcall(function(x) return x, nil end, 42)
        assert(ok and value == 42 and trailing == nil)
        assert(select('#', pcall(function() return nil end)) == 2)
        local success, handled = xpcall(function() error("ordinary") end, function(e)
            assert(string.find(e, "ordinary", 1, true))
            return "handled"
        end)
        assert(not success and handled == "handled")
        "#,
    );
    res.unwrap();
}

#[test]
fn metatables_allow_index_but_reject_gc_finalizers() {
    let lua = new_state().unwrap();
    let (_, res) = script(
        &lua,
        Editor::new(Config::default()),
        r#"
        assert(setmetatable({}, { __index = { x = 42 } }).x == 42)
        for _, gc in ipairs({ false, function() end }) do
            local ok, err = pcall(setmetatable, {}, { __gc = gc })
            assert(not ok and string.find(err, "GC finalizers are disabled", 1, true))
        end
        "#,
    );
    res.unwrap();
}

#[test]
fn word_navigation_does_not_copy_a_long_line_into_lua() {
    let lua = new_state().unwrap();
    let mut bytes = b"hello ".to_vec();
    bytes.resize(17 * 1024 * 1024, b' ');
    bytes.push(0xFF); // Raw bytes separate words, like punctuation.
    bytes.extend_from_slice("끝".as_bytes());
    let end = bytes.len();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    )
    .with_current_buffer(|b| b.with_text(Doc::from_bytes(&bytes)));

    let (ed, fx) = step(ed, Event::Run("forward-word".to_owned()));
    let ed = perform_all(ed, Some(&lua), fx, &RecoveryPolicy::Disabled);
    assert_eq!(ed.window().point, 5, "{}", ed.message());
    let (ed, fx) = step(ed.move_point(end), Event::Run("backward-word".to_owned()));
    let ed = perform_all(ed, Some(&lua), fx, &RecoveryPolicy::Disabled);
    assert_eq!(ed.window().point, end - "끝".len(), "{}", ed.message());
}

#[test]
fn memory_bomb_hits_memory_limit_cleanly() {
    let lua = new_state().unwrap();
    let ed = Editor::new(Config::default());

    let (ed, res) = shell_run_source(
        ed,
        &lua,
        "=init.lua",
        r#"local t = {}; while true do t[#t + 1] = string.rep("x", 65536) end"#,
        &RecoveryPolicy::Disabled,
    );
    assert!(res.is_err(), "memory bomb must hit memory limit");

    let (ed, res) = script(&lua, ed, r#"message("recovered")"#);
    res.unwrap();
    assert_eq!(ed.message(), "recovered");
}

#[test]
fn overwriting_neonemacs_commands_global_does_not_break_dispatch() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );

    let (ed, res) = shell_run_source(
        ed,
        &lua,
        "=init.lua",
        r#"
        neonemacs_commands = nil
        command("greet", function() message("hi from registry") end)
        "#,
        &RecoveryPolicy::Disabled,
    );
    res.unwrap();
    assert!(lua.globals().get::<mlua::Value>(COMMANDS).unwrap().is_nil());

    let (ed, fx) = step(ed, Event::Run("greet".to_owned()));
    let ed = perform_all(ed, Some(&lua), fx, &RecoveryPolicy::Disabled);
    assert_eq!(ed.message(), "hi from registry");
}

#[test]
fn cached_api_functions_survive_across_init_and_command_dispatch() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );

    let (ed, res) = shell_run_source(
        ed,
        &lua,
        "=init.lua",
        r#"
        local buf = buffer
        local msg = message
        command("len", function() msg(tostring(buf.len())) end)
        "#,
        &RecoveryPolicy::Disabled,
    );
    res.unwrap();

    let ed = ed.with_current_buffer(|b| b.with_text(Doc::from_bytes(b"hello")));
    let (ed, fx) = step(ed, Event::Run("len".to_owned()));
    let ed = perform_all(ed, Some(&lua), fx, &RecoveryPolicy::Disabled);
    assert_eq!(ed.message(), "5");
}

#[test]
fn bundled_commands_recover_from_shadowed_api_globals() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    )
    .with_current_buffer(|b| b.with_text(Doc::from_bytes(b"hello")));
    let (ed, res) = shell_run_source(
        ed,
        &lua,
        "=init.lua",
        "buffer.point = nil; buffer = nil",
        &RecoveryPolicy::Disabled,
    );
    res.unwrap();

    let (ed, fx) = step(ed, Event::Run("forward-word".to_owned()));
    let ed = perform_all(ed, Some(&lua), fx, &RecoveryPolicy::Disabled);
    assert_eq!(ed.window().point, 5, "{}", ed.message());
}

#[test]
fn fill_paragraph_handles_a_line_larger_than_the_lua_heap() {
    let lua = new_state().unwrap();
    let long_word = vec![b'a'; 17 << 20];
    let paragraph = |separator| {
        DocBuilder::new()
            .push_bytes(&long_word)
            .push_bytes(separator)
            .push_bytes(b"b")
            .finish()
    };
    let ed = bootstrap(Editor::default(), &lua, &RecoveryPolicy::Disabled)
        .with_current_buffer(|b| b.with_text(paragraph(b"   ")));
    let (ed, fx) = step(ed, Event::Run("fill-paragraph".to_owned()));
    let ed = perform_all(ed, Some(&lua), fx, &RecoveryPolicy::Disabled);
    assert_eq!(ed.message(), "");
    assert_eq!(*ed.buffer().text(), paragraph(b"\n"));
}

#[test]
fn comment_dwim_handles_a_region_larger_than_the_lua_instruction_budget() {
    let lua = new_state().unwrap();
    let ed = bootstrap(Editor::default(), &lua, &RecoveryPolicy::Disabled);
    let blank_lines = "\n".repeat(150_000);
    let original = Doc::from_bytes(format!("first{blank_lines}last\n").as_bytes());
    let (ed, id) = ed.add_buffer("large.rs", original.clone(), Backing::None);
    let ed = ed
        .switch_to(id)
        .with_current_buffer(|b| b.set_mark(Some(original.total_bytes())));
    let (ed, fx) = step(ed, Event::Run("comment-dwim".to_owned()));
    let ed = perform_all(ed, Some(&lua), fx, &RecoveryPolicy::Disabled);
    assert_eq!(ed.message(), "");
    assert_eq!(
        *ed.buffer().text(),
        Doc::from_bytes(format!("// first{blank_lines}// last\n").as_bytes())
    );
    let (ed, fx) = step(ed, Event::Run("undo".to_owned()));
    let ed = perform_all(ed, Some(&lua), fx, &RecoveryPolicy::Disabled);
    assert_eq!(*ed.buffer().text(), original);
}

#[test]
fn fill_paragraph_and_comment_dwim_preserve_point_when_view_only() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );
    let cfg = ed
        .config()
        .clone()
        .set(Setting::FillColumn, Value::Int(10))
        .unwrap();
    let ed = ed.set_config(cfg);

    let (ed, id) = ed.add_buffer(
        "test.rs",
        Doc::from_bytes(b"    hello world foo bar"),
        Backing::None,
    );
    let ed = ed
        .with_buffer(id, |b| b.set_view_only(true))
        .with_window(|w| Window {
            buffer: id,
            point: 12,
            ..w
        });

    let (ed, res) = script(&lua, ed, r#"run("fill-paragraph")"#);
    res.unwrap();
    assert_eq!(
        *ed.buffer().text(),
        Doc::from_bytes(b"    hello world foo bar")
    );
    assert_eq!(ed.window().point, 12);
    assert_eq!(ed.message(), "Buffer is read-only");

    let (ed, res) = script(&lua, ed, r#"run("comment-dwim")"#);
    res.unwrap();
    assert_eq!(
        *ed.buffer().text(),
        Doc::from_bytes(b"    hello world foo bar")
    );
    assert_eq!(ed.window().point, 12);
    assert_eq!(ed.message(), "Buffer is read-only");
}

#[test]
fn comment_dwim_preserves_cursor_in_indentation_and_multiline_uncomment() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );
    let (ed, id) = ed.add_buffer(
        "test.rs",
        Doc::from_bytes(b"    let x = 1;\n    let y = 2;"),
        Backing::None,
    );
    let ed = ed.with_window(|w| Window {
        buffer: id,
        point: 2,
        ..w
    });

    // Cursor inside leading indentation stays at byte 2 across comment & uncomment.
    let (ed, res) = script(&lua, ed, r#"run("comment-dwim")"#);
    res.unwrap();
    assert_eq!(
        *ed.buffer().text(),
        Doc::from_bytes(b"    // let x = 1;\n    let y = 2;")
    );
    assert_eq!(ed.window().point, 2);

    let (ed, res) = script(&lua, ed, r#"run("comment-dwim")"#);
    res.unwrap();
    assert_eq!(
        *ed.buffer().text(),
        Doc::from_bytes(b"    let x = 1;\n    let y = 2;")
    );
    assert_eq!(ed.window().point, 2);

    // Multi-line uncomment keeps cursor on 'y' in line 2.
    let ed = ed
        .with_current_buffer(|b| {
            b.with_text(Doc::from_bytes(b"    // let x = 1;\n    // let y = 2;"))
                .set_mark(Some(0))
        })
        .move_point(29);
    let (ed, res) = script(&lua, ed, r#"run("comment-dwim")"#);
    res.unwrap();
    assert_eq!(
        *ed.buffer().text(),
        Doc::from_bytes(b"    let x = 1;\n    let y = 2;")
    );
    assert_eq!(ed.window().point, 23);
    assert_eq!(ed.buffer().mark(), Some(0));
}

#[test]
fn comment_dwim_ignores_inactive_mark() {
    let lua = new_state().unwrap();
    let ed = bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );
    let (ed, id) = ed.add_buffer(
        "test.rs",
        Doc::from_bytes(b"let x = 1;\nlet y = 2;"),
        Backing::None,
    );
    let ed = ed
        .with_window(|w| Window {
            buffer: id,
            point: 15,
            ..w
        })
        .with_current_buffer(|b| b.set_mark(Some(0)).deactivate_mark());

    let (ed, res) = script(&lua, ed, r#"run("comment-dwim")"#);
    res.unwrap();
    assert_eq!(
        *ed.buffer().text(),
        Doc::from_bytes(b"let x = 1;\n// let y = 2;")
    );
}

#[test]
fn lua_view_mode_recenter_and_window_commands_work() {
    let (lua, ed) = bootstrapped();
    let lines: String = (0..30).map(|i| format!("l{i}\n")).collect();
    let ed = ed
        .with_current_buffer(|b| b.with_text(Doc::from_bytes(lines.as_bytes())))
        .with_window(|w| Window {
            height: 10,
            point: 0,
            top: 0,
            ..w
        });

    // view-mode toggles read-only and sets message
    let ed = perform_event(ed, Some(&lua), Event::Run("view-mode".to_owned()));
    assert!(ed.buffer().view_only());
    assert_eq!(ed.message(), "View mode on");
    let ed = perform_event(ed, Some(&lua), Event::Run("view-mode".to_owned()));
    assert!(!ed.buffer().view_only());
    assert_eq!(ed.message(), "View mode off");

    // recenter puts point line on middle row and clamps to start
    let line20 = ed.buffer().text().line_to_offset(20).unwrap();
    let ed = ed.with_window(|w| Window {
        point: line20,
        top: 0,
        ..w
    });
    let ed = perform_event(ed, Some(&lua), Event::Run("recenter".to_owned()));
    assert_eq!(
        ed.window().top,
        ed.buffer().text().line_to_offset(15).unwrap()
    );
    assert_eq!(ed.window().point, line20);

    // Clamp to line 0 when point is within half a viewport of the start
    let line2 = ed.buffer().text().line_to_offset(2).unwrap();
    let ed = ed.with_window(|w| Window {
        point: line2,
        top: line20,
        ..w
    });
    let ed = perform_event(ed, Some(&lua), Event::Run("recenter".to_owned()));
    assert_eq!(ed.window().top, 0);
    assert_eq!(ed.window().point, line2);

    // Safe before first render (height == 0): point's own line becomes top
    let ed = ed.with_window(|w| Window {
        height: 0,
        point: line20,
        top: 0,
        ..w
    });
    let ed = perform_event(ed, Some(&lua), Event::Run("recenter".to_owned()));
    assert_eq!(ed.window().top, line20);
    assert_eq!(ed.window().point, line20);

    // split-window-below, split-window-right, other-window, delete-other-windows
    let ed = perform_event(ed, Some(&lua), Event::Run("split-window-below".to_owned()));
    assert_eq!(ed.windows().leaf_count(), 2);
    let ed = perform_event(ed, Some(&lua), Event::Run("split-window-right".to_owned()));
    assert_eq!(ed.windows().leaf_count(), 3);
    let ed = perform_event(ed, Some(&lua), Event::Run("other-window".to_owned()));
    let ed = perform_event(
        ed,
        Some(&lua),
        Event::Run("delete-other-windows".to_owned()),
    );
    assert_eq!(ed.windows().leaf_count(), 1);
}
