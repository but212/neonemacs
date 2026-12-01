#![allow(dead_code)]

use mlua::Lua;
use neonemacs::core::effect::Event;
use neonemacs::core::{Code, Editor, Key, doc_range_bytes, parse_key, step};
use neonemacs::shell::RecoveryPolicy;

pub fn bootstrap(ed: Editor, lua: &Lua) -> Editor {
    neonemacs::shell::lua::bootstrap(ed, lua, &RecoveryPolicy::Disabled)
}

pub fn handle(ed: Editor, lua: Option<&Lua>, event: Event) -> Editor {
    let (ed, effects) = step(ed, event);
    neonemacs::shell::perform_all(ed, lua, effects, &RecoveryPolicy::Disabled)
}

pub fn press(ed: Editor, key: Key) -> Editor {
    handle(ed, None, Event::Key(key))
}

pub fn keys(mut ed: Editor, s: &str) -> Editor {
    for token in s.split_whitespace() {
        ed = press(ed, parse_key(token).unwrap());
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
        ed = press(ed, Key::plain(code));
    }
    ed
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
