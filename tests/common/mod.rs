#![allow(dead_code)]

use crossterm::event::{
    Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers,
};
use mlua::Lua;
use neonemacs::core::effect::Event;
use neonemacs::core::{Code, Editor, Key, doc_range_bytes, parse_key, step};
use neonemacs::shell::session::ShellSession;
use neonemacs::shell::{RecoveryPolicy, perform_all};

pub fn handle(ed: Editor, lua: Option<&Lua>, event: Event) -> Editor {
    let (ed, effects) = step(ed, event);
    perform_all(ed, lua, effects, &RecoveryPolicy::Disabled)
}

pub fn keys(mut ed: Editor, s: &str) -> Editor {
    for token in s.split_whitespace() {
        ed = handle(ed, None, Event::Key(parse_key(token).unwrap()));
    }
    ed
}

pub fn typ(mut ed: Editor, s: &str) -> Editor {
    for c in s.chars() {
        let code = if c == '\n' {
            Code::Enter
        } else {
            Code::Char(c)
        };
        ed = handle(ed, None, Event::Key(Key::plain(code)));
    }
    ed
}

pub fn term_press(code: KeyCode, modifiers: KeyModifiers) -> TermEvent {
    TermEvent::Key(KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    })
}

pub fn session_type(session: &mut ShellSession, s: &str) {
    for c in s.chars() {
        session.handle_event(&term_press(KeyCode::Char(c), KeyModifiers::NONE));
    }
}

pub fn text(ed: &Editor) -> String {
    let doc = ed.buffer().text();
    String::from_utf8_lossy(&doc_range_bytes(doc, 0..doc.total_bytes())).into_owned()
}

pub fn private_tempdir() -> tempfile::TempDir {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.prefix("recovery-").tempdir().unwrap()
}
