#![allow(dead_code)]

use mlua::Lua;
use neonemacs::core::effect::{Effects, Event};
use neonemacs::core::render::windows_with_areas;
use neonemacs::core::{Code, Editor, Key, doc_range_bytes, parse_key, step};
use neonemacs::shell::render::{Cell, render_windows_into};
use neonemacs::shell::startup::FileArg;
use neonemacs::shell::{RecoveryPolicy, ShellOutcome};
use std::path::Path;

pub fn bootstrap(ed: Editor, lua: &Lua) -> Editor {
    neonemacs::shell::lua::bootstrap(ed, lua, &RecoveryPolicy::Disabled)
}

pub fn perform_all(ed: Editor, lua: Option<&Lua>, effects: Effects) -> Editor {
    neonemacs::shell::perform_all(ed, lua, effects, &RecoveryPolicy::Disabled)
}

pub fn handle_interactive(
    ed: Editor,
    lua: Option<&Lua>,
    event: Event,
    shell_busy: bool,
) -> (Editor, ShellOutcome) {
    neonemacs::shell::handle_interactive(ed, lua, event, shell_busy, &RecoveryPolicy::Disabled)
}

pub fn handle(ed: Editor, lua: Option<&Lua>, event: Event) -> Editor {
    let (ed, effects) = step(ed, event);
    perform_all(ed, lua, effects)
}

pub fn press(ed: Editor, key: Key) -> Editor {
    handle(ed, None, Event::Key(key))
}

pub fn parse_keys(s: &str) -> Result<Vec<Key>, String> {
    s.split_whitespace().map(parse_key).collect()
}

pub fn keys(mut ed: Editor, s: &str) -> Editor {
    for k in parse_keys(s).unwrap() {
        ed = press(ed, k);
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

pub fn open_files_with_recovery_dir(
    ed: Editor,
    lua: Option<&Lua>,
    files: &[FileArg],
    rec_dir: &Path,
) -> Editor {
    neonemacs::shell::startup::open_files(
        ed,
        lua,
        files,
        &RecoveryPolicy::explicit(rec_dir.to_owned()),
    )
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    cells: Vec<Cell>,
    cols: usize,
    pub cursor: (usize, usize),
}

impl Frame {
    pub fn row_count(&self) -> usize {
        self.cells.len().checked_div(self.cols).unwrap_or(0)
    }

    pub fn row(&self, y: usize) -> &[Cell] {
        if self.cols == 0 {
            return &[];
        }
        let start = y * self.cols;
        &self.cells[start..start + self.cols]
    }

    pub fn rows(&self) -> impl Iterator<Item = &[Cell]> {
        let step = self.cols.max(1);
        self.cells
            .chunks_exact(step)
            .take(if self.cols == 0 { 0 } else { usize::MAX })
    }

    pub fn row_strings(&self) -> Vec<String> {
        self.rows()
            .map(|row| row.iter().map(|c| c.glyph.as_str()).collect::<String>())
            .collect()
    }
}

pub fn frame(ed: &Editor, cols: usize, rows: usize) -> Frame {
    let mut cells = Vec::new();
    let cursor = render_windows_into(
        ed,
        cols,
        rows,
        windows_with_areas(ed, cols, rows),
        &mut cells,
    );
    Frame {
        cells,
        cols,
        cursor,
    }
}
