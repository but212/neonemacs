//! C-07, C-08, I-16: Syntax highlighting and styled render without character width or cursor distortion.

use crossterm::queue;
use crossterm::style::{Color, Print, SetForegroundColor};
use neonemacs::core::render;
use neonemacs::core::{Backing, Config, Doc, Editor, Window};
use neonemacs::shell::lua;
use neonemacs::shell::render::render_windows_into;
use neonemacs::shell::session::ShellSession;
use neonemacs::shell::{RecoveryPolicy, SessionConfig};
use neonemacs_syntax::{SyntaxDef, TokenKind, highlight_line, token_at};

#[test]
fn syntax_lexer_detects_and_tokenizes_multiple_languages() {
    let lua = lua::new_state().unwrap();
    let ed = lua::bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    );
    let reg = ed.syntax_registry();

    // Rust
    assert_eq!(
        reg.find_by_filename("lib.rs").map(SyntaxDef::name),
        Some("rust")
    );
    let rust_line = "let x = 10; // assign";
    let rust_tokens = highlight_line(
        reg.find_by_filename("lib.rs"),
        &Doc::from_bytes(rust_line.as_bytes()),
        0..rust_line.len(),
    );
    assert_eq!(token_at(&rust_tokens, 0), Some(TokenKind::Keyword)); // "let"
    assert_eq!(token_at(&rust_tokens, 8), Some(TokenKind::Number)); // "10"
    assert_eq!(token_at(&rust_tokens, 13), Some(TokenKind::Comment)); // "// assign"

    // Python
    assert_eq!(
        reg.find_by_filename("script.py").map(SyntaxDef::name),
        Some("python")
    );
    let py_line = "def foo(): # comment";
    let py_tokens = highlight_line(
        reg.find_by_filename("script.py"),
        &Doc::from_bytes(py_line.as_bytes()),
        0..py_line.len(),
    );
    assert_eq!(token_at(&py_tokens, 0), Some(TokenKind::Keyword)); // "def"
    assert_eq!(token_at(&py_tokens, 11), Some(TokenKind::Comment)); // "# comment"

    // C
    assert_eq!(
        reg.find_by_filename("main.c").map(SyntaxDef::name),
        Some("c")
    );
    let c_line = "int a = 0; return a;";
    let c_tokens = highlight_line(
        reg.find_by_filename("main.c"),
        &Doc::from_bytes(c_line.as_bytes()),
        0..c_line.len(),
    );
    assert_eq!(token_at(&c_tokens, 0), Some(TokenKind::Type)); // "int"
    assert_eq!(token_at(&c_tokens, 8), Some(TokenKind::Number)); // "0"
    let ret_idx = c_line.find("return").unwrap();
    assert_eq!(token_at(&c_tokens, ret_idx), Some(TokenKind::Keyword)); // "return"

    // Lua
    assert_eq!(
        reg.find_by_filename("init.lua").map(SyntaxDef::name),
        Some("lua")
    );
    let lua_line = "local v = 'str' -- comment";
    let lua_tokens = highlight_line(
        reg.find_by_filename("init.lua"),
        &Doc::from_bytes(lua_line.as_bytes()),
        0..lua_line.len(),
    );
    assert_eq!(token_at(&lua_tokens, 0), Some(TokenKind::Keyword)); // "local"
    assert_eq!(token_at(&lua_tokens, 10), Some(TokenKind::String)); // 'str'
    assert_eq!(token_at(&lua_tokens, 16), Some(TokenKind::Comment)); // -- comment
}

#[test]
fn styled_render_preserves_column_and_cursor_positions() {
    let lua = lua::new_state().unwrap();
    let ed = lua::bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    )
    .with_current_buffer(|b| {
        b.set_name("test.rs")
            .with_text(Doc::from_bytes(b"fn main() {\n    let x = 42;\n}\n"))
            .set_backing(Backing::None)
    });

    let (cols, rows) = (40, 10);
    let (ed, windows) = render::scroll_with_areas(ed, cols, rows);
    let mut cells = Vec::new();
    let cursor = render_windows_into(&ed, cols, rows, windows, &mut cells);
    assert_eq!(cells.len(), cols * rows);
    let mut rendered = cells.chunks_exact(cols);
    let first = rendered.next().unwrap();
    let second = rendered.next().unwrap();

    // Rows must be exactly formatted text without ANSI codes embedded
    let first_text: String = first.iter().map(|c| c.glyph.as_str()).collect();
    let second_text: String = second.iter().map(|c| c.glyph.as_str()).collect();
    assert!(first_text.starts_with("fn main() {"));
    assert!(second_text.starts_with("    let x = 42;"));

    // Style in Cell grid must be populated with 1:1 cell alignment
    assert_eq!(first[0].style, TokenKind::Keyword); // "f"
    assert_eq!(first[1].style, TokenKind::Keyword); // "n"
    assert_eq!(first[2].style, TokenKind::Normal); // " "
    assert_eq!(first[3].style, TokenKind::Normal); // "m"

    // "    let"
    assert_eq!(second[4].style, TokenKind::Keyword); // "l"
    assert_eq!(second[5].style, TokenKind::Keyword); // "e"
    assert_eq!(second[6].style, TokenKind::Keyword); // "t"
    let pos_42 = second_text.find("42").unwrap();
    assert_eq!(second[pos_42].style, TokenKind::Number);
    assert_eq!(second[pos_42 + 1].style, TokenKind::Number);

    // Cursor position remains unaffected (I-16)
    assert_eq!(cursor, (0, 0));
}

#[test]
fn shell_session_render_sized_wide_hangul_and_scroll_writeback() {
    let src = "let s = \"가나다\"; let n = 7; // 주석\nline2\nline3\nline4\n";
    let ed = Editor::new(Config::default())
        .with_current_buffer(|b| {
            b.set_name("hangul.rs")
                .with_text(Doc::from_bytes(src.as_bytes()))
                .set_backing(Backing::None)
        })
        // Place point on line 4 so `render::scroll` must scroll `window().top`
        .with_window(|w| Window {
            point: src.len() - 2,
            ..w
        });

    let lua = lua::new_state().unwrap();
    let mut session = ShellSession::start(
        lua::bootstrap(ed, &lua, &RecoveryPolicy::Disabled),
        lua,
        SessionConfig::default(),
    );
    let mut out = Vec::new();

    // Height 3 (1 body row + 1 status row + 1 echo row): forces vertical scroll to line 4
    session.render_sized(&mut out, 40, 3).unwrap();
    assert!(
        session.ed.window().top > 0,
        "render_sized must persist scrolled window.top back into session.ed"
    );

    // Move point back to 0 and render with full height so row 0 ("let s = \"가나다\"...") is drawn
    session.ed = session.ed.with_window(|w| Window { point: 0, ..w });
    let mut out_top = Vec::new();
    session.render_sized(&mut out_top, 40, 5).unwrap();

    // Verify that after the wide string `"가나다"`, `let` is still styled Cyan and `7` is styled Yellow
    let mut expected_fragment = Vec::new();
    queue!(
        &mut expected_fragment,
        SetForegroundColor(Color::Green),
        Print("\"가나다\""),
        SetForegroundColor(Color::Reset),
        Print("; "),
        SetForegroundColor(Color::Cyan),
        Print("let"),
        SetForegroundColor(Color::Reset),
        Print(" n = "),
        SetForegroundColor(Color::Yellow),
        Print("7"),
        SetForegroundColor(Color::Reset)
    )
    .unwrap();

    assert!(
        out_top
            .windows(expected_fragment.len())
            .any(|w| w == expected_fragment.as_slice()),
        "ANSI colors after wide Hangul string must not shift"
    );
}

#[test]
fn raw_non_utf8_bytes_do_not_shift_syntax_highlighting() {
    let lua = lua::new_state().unwrap();
    // Raw invalid UTF-8 bytes: \xe4\xb8 inside string literal on the same line
    let src = b"let a = \"\xe4\xb8\"; let x = 7;\n";
    let ed = lua::bootstrap(
        Editor::new(Config::default()),
        &lua,
        &RecoveryPolicy::Disabled,
    )
    .with_current_buffer(|b| {
        b.set_name("test.rs")
            .with_text(Doc::from_bytes(src))
            .set_backing(Backing::None)
    });

    let (cols, rows) = (40, 5);
    let windows = render::windows_with_areas(&ed, cols, rows);
    let mut cells = Vec::new();
    render_windows_into(&ed, cols, rows, windows, &mut cells);
    let first_row = cells.chunks_exact(cols).next().unwrap();

    // Find "let x = 7;" in first_row
    // 'l', 'e', 't' of second let are at cells 14, 15, 16
    assert_eq!(first_row[14].glyph, "l");
    assert_eq!(
        first_row[14].style,
        TokenKind::Keyword,
        "second 'let' keyword style was shifted or corrupted by raw bytes!"
    );
    assert_eq!(first_row[15].glyph, "e");
    assert_eq!(first_row[15].style, TokenKind::Keyword);
    assert_eq!(first_row[16].glyph, "t");
    assert_eq!(first_row[16].style, TokenKind::Keyword);

    // '7' is at cell 22
    assert_eq!(first_row[22].glyph, "7");
    assert_eq!(first_row[22].style, TokenKind::Number);
}
