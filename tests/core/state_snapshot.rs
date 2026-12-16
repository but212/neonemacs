//! Characterization of `Editor` state through public accessors (plan editor-state-boundary, C-01..C-07).
//! The assertions read only the facade, so they keep holding while the fields are regrouped.

use crate::common::{handle, keys, text, typ};
use neonemacs::core::Backing;
use neonemacs::core::BufferId;
use neonemacs::core::Config;
use neonemacs::core::Doc;
use neonemacs::core::effect::Event;
use neonemacs::core::parse_key;
use neonemacs::core::{Confirm, Editor, LastCommand, Mode, Setting, Value, Window};
use neonemacs::shell::RecoveryPolicy;
use neonemacs::shell::lua::{self, new_state};

#[derive(Debug, PartialEq)]
struct Snapshot {
    buffers: Vec<(BufferId, Doc, bool)>,
    windows: Vec<Window>,
    current: Window,
    mode: Mode,
    message: String,
    kill_ring: Vec<Doc>,
    last: LastCommand,
    prev: LastCommand,
    quit: bool,
    config: Config,
}

fn snapshot(ed: &Editor) -> Snapshot {
    Snapshot {
        buffers: ed
            .buffers()
            .iter()
            .map(|b| (b.id(), b.text().clone(), b.modified()))
            .collect(),
        windows: ed.windows().windows().into_iter().copied().collect(),
        current: *ed.window(),
        mode: ed.mode().clone(),
        message: ed.message().to_owned(),
        kill_ring: ed.kill_ring().entries().to_vec(),
        last: ed.last(),
        prev: ed.prev(),
        quit: ed.quit(),
        config: ed.config().clone(),
    }
}

#[test]
fn mixed_session_snapshot() {
    // C-01: typing, a prefix that quits, undo, and typing again.
    let ed = typ(Editor::default(), "hello world");
    assert_eq!(text(&ed), "hello world");
    assert_eq!(ed.window().point, 11);
    assert_eq!(ed.mode(), &Mode::normal());

    let ed = keys(ed, "C-x C-g");
    assert_eq!(ed.mode(), &Mode::normal());
    assert_eq!(ed.message(), "Quit");

    let ed = keys(ed, "C-/");
    assert_eq!(text(&ed), "");

    let ed = typ(ed, "ab");
    assert_eq!(text(&ed), "ab");
    assert_eq!(ed.window().point, 2);
    assert!(!ed.quit());
}

#[test]
fn kill_chain_across_commands() {
    // C-02: consecutive kills share one entry; a command between them starts a new one.
    let lua = new_state().unwrap();
    let ed = lua::bootstrap(Editor::default(), &lua, &RecoveryPolicy::Disabled);
    let ed = typ(ed, "aaa\nbbb\nccc").move_point(0);
    let c_k = parse_key("C-k").unwrap();

    let ed = handle(ed, Some(&lua), Event::Key(c_k));
    let ed = handle(ed, Some(&lua), Event::Key(c_k));
    assert_eq!(ed.kill_ring().entries(), &[Doc::from_bytes(b"aaa\n")]);
    assert_eq!(text(&ed), "bbb\nccc");

    let ed = typ(ed, "x");
    assert_eq!(text(&ed), "xbbb\nccc");

    let ed = handle(ed, Some(&lua), Event::Key(c_k));
    let kill_ring = ed.kill_ring().entries();
    assert_eq!(kill_ring.len(), 2);
    assert_eq!(kill_ring.last(), Some(&Doc::from_bytes(b"bbb")));
    assert_eq!(text(&ed), "x\nccc");
}

#[test]
fn kill_retargets_windows() {
    // C-04: a window showing a killed buffer moves to another; killing the last buffer leaves *scratch*.
    let (ed, b2) = Editor::default().add_buffer("b2", Doc::from_bytes(b"x"), Backing::None);
    let ed = ed.with_window(|w| Window { buffer: b2, ..w });
    let ed = ed.kill_buffer_id(b2);
    assert_ne!(ed.window().buffer, b2);
    assert_eq!(ed.buffers().len(), 1);

    let id = ed.window().buffer;
    let ed = ed.kill_buffer_id(id);
    assert_eq!(ed.buffers().len(), 1);
    assert_eq!(ed.buffer().name(), "*scratch*");
    assert_eq!(text(&ed), "");
}

#[test]
fn settings_round_trip() {
    // C-05: settings and command registration change only their own state.
    let ed = Editor::default();
    let before = snapshot(&ed);
    let config = Config::default()
        .set(Setting::FillColumn, Value::Int(99))
        .unwrap();
    let ed = ed.set_config(config.clone()).register_command("my-cmd");
    assert_eq!(ed.config().fill_column(), 99);
    assert!(ed.commands().contains("my-cmd"));
    assert_eq!(snapshot(&ed), Snapshot { config, ..before });
}

#[test]
fn confirm_round_trip() {
    // C-07: `n` and C-g cancel and keep the buffer; `y` confirms.
    let mut ed = typ(Editor::default(), "x");
    let id = ed.window().buffer;

    for (key, expected_msg, expected_text) in [
        ("n", Some("Quit"), "x"),
        ("C-g", None, "x"),
        ("y", None, ""),
    ] {
        ed = ed.confirm(Confirm::KillModified(id), "Kill modified buffer? (y or n)");
        assert!(matches!(ed.mode(), Mode::Confirm { .. }));
        ed = keys(ed, key);
        assert_eq!(ed.mode(), &Mode::normal());
        if let Some(msg) = expected_msg {
            assert_eq!(ed.message(), msg);
        }
        assert_eq!(text(&ed), expected_text);
    }
}
