//! Lua `syntax.register`: declares syntax definitions from Lua.

use super::{active_context, mutate_editor};
use crate::core::SyntaxDef;
use mlua::{Lua, Table};

pub(super) fn install_syntax_api(lua: &Lua, g: &Table) -> mlua::Result<()> {
    let syntax_table = lua.create_table()?;
    syntax_table.set(
        "register",
        lua.create_function(|lua, (name, spec): (String, Table)| {
            // Table lookups can invoke Lua metamethods; release the app-data borrow first.
            let cell = std::rc::Rc::clone(&active_context(lua)?.cell);
            let def = parse_syntax_def(name, &spec)?;
            mutate_editor(&cell, |ed| ed.with_syntax_registry(|reg| reg.register(def)));
            Ok(())
        })?,
    )?;
    g.set("syntax", syntax_table)?;
    Ok(())
}

fn parse_strict_string(value: &mlua::Value, err_msg: &str) -> mlua::Result<String> {
    match value {
        mlua::Value::String(s) => s
            .to_str()
            .map(|s| s.to_owned())
            .map_err(|_| mlua::Error::RuntimeError(err_msg.to_string())),
        _ => Err(mlua::Error::RuntimeError(err_msg.to_string())),
    }
}

fn parse_optional_string(spec: &Table, key: &str) -> mlua::Result<Option<String>> {
    let err_msg = format!("{key} must be a string");
    match spec.get::<mlua::Value>(key)? {
        mlua::Value::Nil => Ok(None),
        val => parse_strict_string(&val, &err_msg).map(Some),
    }
}

fn parse_optional_string_array(
    spec: &Table,
    key: &str,
    err_msg: &str,
) -> mlua::Result<Option<Vec<String>>> {
    let invalid = || mlua::Error::RuntimeError(err_msg.to_owned());
    let Some(table) = spec.get::<Option<Table>>(key).map_err(|_| invalid())? else {
        return Ok(None);
    };
    let len = table.raw_len();
    // Reject non-array keys; raw indexed reads below reject any holes.
    if table
        .pairs::<mlua::Value, mlua::Value>()
        .take(len + 1)
        .count()
        != len
    {
        return Err(invalid());
    }
    (1..=len)
        .map(|i| parse_strict_string(&table.raw_get(i)?, err_msg))
        .collect::<mlua::Result<Vec<_>>>()
        .map(Some)
}

fn parse_string_list(spec: &Table, key: &str) -> mlua::Result<Vec<String>> {
    let err_msg = format!("{key} must be an array of strings");
    Ok(parse_optional_string_array(spec, key, &err_msg)?.unwrap_or_default())
}

fn parse_optional_bool(spec: &Table, key: &str) -> mlua::Result<bool> {
    match spec.get::<mlua::Value>(key)? {
        mlua::Value::Nil => Ok(false),
        mlua::Value::Boolean(b) => Ok(b),
        _ => Err(mlua::Error::RuntimeError(format!(
            "{key} must be a boolean"
        ))),
    }
}

fn parse_block_comment(spec: &Table) -> mlua::Result<Option<(String, String)>> {
    let err_msg = "block_comment must be a 2-element array of strings";
    let Some(delimiters) = parse_optional_string_array(spec, "block_comment", err_msg)? else {
        return Ok(None);
    };
    let [open, close] = delimiters
        .try_into()
        .map_err(|_| mlua::Error::RuntimeError(err_msg.to_owned()))?;
    Ok(Some((open, close)))
}

fn parse_syntax_def(name: String, spec: &Table) -> mlua::Result<SyntaxDef> {
    if name.trim().is_empty() {
        return Err(mlua::Error::RuntimeError(
            "syntax name must not be empty".to_string(),
        ));
    }

    let extensions = parse_string_list(spec, "extensions")?;
    let filenames = parse_string_list(spec, "filenames")?;
    if extensions.is_empty() && filenames.is_empty() {
        return Err(mlua::Error::RuntimeError(
            "syntax spec must have at least one extension or filename".to_string(),
        ));
    }

    let line_comment = parse_optional_string(spec, "line_comment")?;
    let block_comment = parse_block_comment(spec)?;
    let nested_block_comments = parse_optional_bool(spec, "nested_block_comments")?;
    let keywords = parse_string_list(spec, "keywords")?;
    let types = parse_string_list(spec, "types")?;
    let case_insensitive = parse_optional_bool(spec, "case_insensitive")?;
    let single_quote_char_only = parse_optional_bool(spec, "single_quote_char_only")?;
    let raw_strings = parse_optional_bool(spec, "raw_strings")?;
    let heading_prefix = parse_optional_string(spec, "heading")?;
    if heading_prefix.as_deref() == Some("") {
        return Err(mlua::Error::RuntimeError(
            "heading must not be empty".to_string(),
        ));
    }

    let def = SyntaxDef::new(
        name,
        extensions,
        filenames,
        line_comment,
        keywords,
        types,
        case_insensitive,
    )
    .with_heading_prefix(heading_prefix)
    .with_single_quote_char_only(single_quote_char_only)
    .with_raw_strings(raw_strings);
    match (block_comment, nested_block_comments) {
        (Some((open, close)), nested) => def
            .with_block_comment(open, close, nested)
            .map_err(mlua::Error::RuntimeError),
        (None, true) => Err(mlua::Error::RuntimeError(
            "nested_block_comments requires block_comment delimiters".to_owned(),
        )),
        (None, false) => Ok(def),
    }
}

#[cfg(test)]
mod tests {
    use crate::core::Config;
    use crate::core::Editor;
    use crate::core::SyntaxRegistry;
    use crate::shell::lua::new_state;
    use crate::shell::lua::tests::script;
    use crate::shell::test_helpers::bootstrap;

    fn lang_of<'a>(reg: &'a SyntaxRegistry, file: &str) -> Option<&'a str> {
        reg.find_by_filename(file).map(crate::core::SyntaxDef::name)
    }

    fn keyword_in(reg: &SyntaxRegistry, file: &str, word: &str) -> bool {
        reg.find_by_filename(file)
            .is_some_and(|d| d.is_keyword(word))
    }

    fn type_in(reg: &SyntaxRegistry, file: &str, word: &str) -> bool {
        reg.find_by_filename(file).is_some_and(|d| d.is_type(word))
    }

    fn comment_in<'a>(reg: &'a SyntaxRegistry, file: &str) -> Option<&'a str> {
        reg.find_by_filename(file)
            .and_then(crate::core::SyntaxDef::line_comment)
    }

    #[test]
    fn api_syntax_register_and_validation() {
        let lua = new_state().unwrap();
        let ed = Editor::new(Config::default());
        let (ed, result) = script(
            &lua,
            ed,
            r##"syntax.register("mylang", {
                extensions = { "xyz" },
                line_comment = "#",
                keywords = { "fn", "var" }
            })"##,
        );
        result.unwrap();
        assert_eq!(lang_of(ed.syntax_registry(), "file.xyz"), Some("mylang"));
        assert!(keyword_in(ed.syntax_registry(), "file.xyz", "fn"));
        assert_eq!(comment_in(ed.syntax_registry(), "file.xyz"), Some("#"));

        // Validation failures
        for bad in [
            r#"syntax.register("", {})"#,
            r#"syntax.register("bad", { extensions = 123 })"#,
            r#"syntax.register("bad", { keywords = { "foo" } })"#,
            r#"syntax.register("bad", { extensions = { "x" }, line_comment = 123 })"#,
            r#"syntax.register("bad", { extensions = { "x" }, keywords = "fn" })"#,
            r#"syntax.register("bad", { extensions = { "x" }, keywords = { [1] = "fn", [3] = 42 } })"#,
            r#"syntax.register("bad", { extensions = { "x" }, keywords = { [1] = "fn", [3] = "let" } })"#,
            r#"syntax.register("bad", { extensions = { "x" }, keywords = { "fn", extra = "let" } })"#,
            r#"syntax.register("bad", { extensions = { "x" }, types = 42 })"#,
            r#"syntax.register("bad", { extensions = { "x" }, block_comment = "/*" })"#,
            r#"syntax.register("bad", { extensions = { "x" }, block_comment = { "/*" } })"#,
            r#"syntax.register("bad", { extensions = { "x" }, block_comment = { "/*", "*/", "extra" } })"#,
            r#"syntax.register("bad", { extensions = { "x" }, block_comment = { "/*", "*/", [100] = "extra" } })"#,
            r#"syntax.register("bad", { extensions = { "x" }, block_comment = { "", "*/" } })"#,
            r#"syntax.register("bad", { extensions = { "x" }, block_comment = { "/*", "" } })"#,
            r#"syntax.register("bad", { extensions = { "x" }, nested_block_comments = true })"#,
            r#"syntax.register("bad", { extensions = { "x" }, nested_block_comments = true, block_comment = { "!", "!" } })"#,
            r#"syntax.register("bad", { extensions = { "x" }, raw_strings = "yes" })"#,
            r#"syntax.register("bad", { extensions = { "x" }, case_insensitive = 1 })"#,
            r#"syntax.register("bad", { extensions = { "x" }, single_quote_char_only = 1 })"#,
        ] {
            let (_, result) = script(&lua, ed.clone(), bad);
            assert!(result.is_err(), "expected error for: {bad}");
        }

        // Extended fields: filenames, types, case_insensitive
        let (ed, result) = script(
            &lua,
            ed,
            r#"syntax.register("sql", {
                extensions = { "sql" },
                filenames = { "query.sql.txt" },
                case_insensitive = true,
                keywords = { "select" },
                types = { "varchar" }
            })"#,
        );
        result.unwrap();
        assert_eq!(lang_of(ed.syntax_registry(), "query.sql.txt"), Some("sql"));
        assert!(keyword_in(ed.syntax_registry(), "query.sql.txt", "SELECT"));
        assert!(type_in(ed.syntax_registry(), "query.sql.txt", "VARCHAR"));
    }

    #[test]
    fn syntax_spec_index_can_set_host_app_data() {
        let lua = new_state().unwrap();
        let index = lua
            .create_function(|lua, (_spec, key): (mlua::Table, String)| {
                lua.set_app_data(true);
                if key == "extensions" {
                    Ok(Some(lua.create_sequence_from(["xyz"])?))
                } else {
                    Ok(None)
                }
            })
            .unwrap();
        lua.globals().set("host_index", index).unwrap();
        let (ed, result) = script(
            &lua,
            Editor::default(),
            r#"syntax.register("mylang", setmetatable({}, { __index = host_index }))"#,
        );
        result.unwrap();
        assert!(lua.app_data_ref::<bool>().is_some_and(|value| *value));
        assert_eq!(lang_of(ed.syntax_registry(), "file.xyz"), Some("mylang"));
    }

    #[test]
    fn heading_is_a_syntax_field_and_bundled_markdown_uses_it() {
        let lua = new_state().unwrap();
        let ed = bootstrap(Editor::new(Config::default()), &lua);
        let md = ed.syntax_registry().find_by_filename("README.md").unwrap();
        assert_eq!(md.heading_prefix(), Some("#"));
        let (ed, result) = script(
            &lua,
            ed,
            r#"syntax.register("markdown", { extensions = { "md" } })"#,
        );
        result.unwrap();
        let md = ed.syntax_registry().find_by_filename("README.md").unwrap();
        assert_eq!(md.heading_prefix(), None);
        let (_, result) = script(
            &lua,
            ed,
            r#"syntax.register("x", { extensions = { "x" }, heading = "" })"#,
        );
        assert!(result.is_err());
    }

    #[test]
    fn block_comment_and_raw_strings_register_and_highlight_across_lines() {
        use crate::core::{Doc, LexState, TokenKind, highlight_line_with_state};

        let lua = new_state().unwrap();
        let ed = Editor::new(Config::default());
        let (ed, result) = script(
            &lua,
            ed,
            r#"syntax.register("custom", {
                extensions = { "cust" },
                block_comment = { "/*", "*/" },
                raw_strings = true
            })"#,
        );
        result.unwrap();
        let def = ed.syntax_registry().find_by_filename("a.cust").unwrap();
        let doc = Doc::from_bytes(b"/* start\nend */ let\nr#\"a\nb\"#");
        let (t1, s1) = highlight_line_with_state(Some(def), &doc, 0..8, LexState::Normal);
        assert_eq!(
            s1,
            LexState::BlockComment {
                depth: std::num::NonZeroUsize::MIN
            }
        );
        assert!(t1.iter().all(|&t| t == TokenKind::Comment));

        let (t2, s2) = highlight_line_with_state(Some(def), &doc, 9..19, s1);
        assert_eq!(s2, LexState::Normal);
        assert!(t2[..6].iter().all(|&t| t == TokenKind::Comment));

        let (t3, s3) = highlight_line_with_state(Some(def), &doc, 20..24, s2);
        assert_eq!(s3, LexState::RawString { hashes: 1 });
        assert!(t3.iter().all(|&t| t == TokenKind::String));

        let (t4, s4) = highlight_line_with_state(Some(def), &doc, 25..28, s3);
        assert_eq!(s4, LexState::Normal);
        assert!(t4.iter().all(|&t| t == TokenKind::String));
    }

    #[test]
    fn opted_in_block_comments_nest_across_lines() {
        use crate::core::{Doc, LexState, TokenKind, highlight_line_with_state};
        use std::num::NonZeroUsize;

        let lua = new_state().unwrap();
        let (ed, result) = script(
            &lua,
            Editor::default(),
            r#"syntax.register("rust", {
                extensions = { "rs" }, keywords = { "fn" },
                block_comment = { "/*", "*/" }, nested_block_comments = true
            })"#,
        );
        result.unwrap();
        let rust = ed.syntax_registry().find_by_filename("main.rs").unwrap();
        let mut state = LexState::Normal;
        for (line, depth) in [("/* outer /* inner", 2), ("*/ fn still_commented() {}", 1)] {
            let doc = Doc::from_bytes(line.as_bytes());
            let (tokens, next) = highlight_line_with_state(Some(rust), &doc, 0..line.len(), state);
            assert!(tokens.iter().all(|&token| token == TokenKind::Comment));
            assert_eq!(
                next,
                LexState::BlockComment {
                    depth: NonZeroUsize::new(depth).unwrap()
                }
            );
            state = next;
        }
        let doc = Doc::from_bytes(b"*/ fn real() {}");
        let (tokens, next) =
            highlight_line_with_state(Some(rust), &doc, 0..doc.total_bytes(), state);
        assert_eq!(tokens[3], TokenKind::Keyword);
        assert_eq!(next, LexState::Normal);
    }

    #[test]
    fn bundled_multiline_strings_do_not_turn_following_code_into_comments() {
        use crate::core::{Doc, LexState, TokenKind, highlight_line_with_state};

        let lua = new_state().unwrap();
        let ed = bootstrap(Editor::default(), &lua);
        for (file, open, close, code) in [
            ("main.rs", "let s = \"", "\";", "let x = 1;"),
            ("main.cpp", "auto s = R\"tag(", ")tag\";", "return 1;"),
            ("query.sql", "SELECT '", "';", "SELECT 1;"),
        ] {
            let syntax = ed.syntax_registry().find_by_filename(file).unwrap();
            let mut state = LexState::Normal;
            for line in [open, "/*", close] {
                let doc = Doc::from_bytes(line.as_bytes());
                (_, state) = highlight_line_with_state(Some(syntax), &doc, 0..line.len(), state);
            }
            let doc = Doc::from_bytes(code.as_bytes());
            let (tokens, next) =
                highlight_line_with_state(Some(syntax), &doc, 0..code.len(), state);
            assert_eq!(tokens[0], TokenKind::Keyword, "{file}");
            assert_eq!(next, LexState::Normal, "{file}");
        }
    }

    #[test]
    fn rust_comment_text_does_not_start_a_multiline_raw_string() {
        use crate::core::{Backing, Doc, TokenKind, render::scroll_with_areas, switch_to};

        let lua = new_state().unwrap();
        let ed = bootstrap(Editor::default(), &lua);
        let (ed, id) = ed.add_buffer(
            "main.rs",
            Doc::from_bytes(b"/* r#\" */\nfn main() {}"),
            Backing::None,
        );
        let (ed, _) = scroll_with_areas(switch_to(ed, id), 80, 5);
        let frame = crate::shell::render::frame(&ed, 80, 5);
        assert_eq!(frame.row(1)[0].style, TokenKind::Keyword);
    }

    #[test]
    fn javascript_regex_literal_does_not_start_a_multiline_comment() {
        use crate::core::{Doc, LexState, TokenKind, highlight_line_with_state};

        let lua = new_state().unwrap();
        let ed = bootstrap(Editor::new(Config::default()), &lua);
        let syntax = ed.syntax_registry().find_by_filename("main.js").unwrap();
        let first = b"const slashOrStar = /[/*]/;";
        let second = b"const next = true;";
        let doc = Doc::from_bytes(&[first.as_slice(), b"\n", second].concat());
        let (_, state) =
            highlight_line_with_state(Some(syntax), &doc, 0..first.len(), LexState::Normal);
        assert_eq!(state, LexState::Normal);
        let (tokens, _) = highlight_line_with_state(
            Some(syntax),
            &doc,
            first.len() + 1..doc.total_bytes(),
            state,
        );
        assert_eq!(tokens[0], TokenKind::Keyword);
    }

    #[test]
    fn go_raw_string_does_not_start_a_multiline_comment() {
        use crate::core::{Doc, LexState, TokenKind, highlight_line_with_state};

        let lua = new_state().unwrap();
        let ed = bootstrap(Editor::new(Config::default()), &lua);
        let syntax = ed.syntax_registry().find_by_filename("main.go");
        let mut state = LexState::Normal;
        for line in ["const s = `", "/*", "`"] {
            let doc = Doc::from_bytes(line.as_bytes());
            (_, state) = highlight_line_with_state(syntax, &doc, 0..line.len(), state);
        }
        let line = b"var x = 1";
        let doc = Doc::from_bytes(line);
        let (tokens, state) = highlight_line_with_state(syntax, &doc, 0..line.len(), state);
        assert_eq!(tokens[0], TokenKind::Keyword);
        assert_eq!(state, LexState::Normal);
    }

    #[test]
    fn bundled_syntax_loaded_by_default() {
        let lua = new_state().unwrap();
        let ed = bootstrap(Editor::new(Config::default()), &lua);
        let reg = ed.syntax_registry();
        assert_eq!(lang_of(reg, "main.rs"), Some("rust"));
        assert_eq!(lang_of(reg, "script.py"), Some("python"));
        assert_eq!(lang_of(reg, "index.js"), Some("javascript"));
        assert_eq!(lang_of(reg, "config.lua"), Some("lua"));
        assert_eq!(lang_of(reg, "app.go"), Some("go"));
        assert_eq!(lang_of(reg, "build.sh"), Some("shell"));
        assert_eq!(lang_of(reg, "README.md"), Some("markdown"));
        assert_eq!(lang_of(reg, "main.c"), Some("c"));
        assert_eq!(lang_of(reg, "Makefile"), Some("makefile"));
        assert_eq!(lang_of(reg, "Cargo.toml"), Some("toml"));
        assert_eq!(lang_of(reg, "query.sql"), Some("sql"));
        assert!(type_in(reg, "main.rs", "i32"));
        assert!(keyword_in(reg, "query.sql", "SELECT"));
        assert!(type_in(reg, "query.sql", "VARCHAR"));
        assert!(keyword_in(reg, "build.sh", "if"));
        assert!(
            reg.find_by_filename("main.rs")
                .is_some_and(|d| d.single_quote_char_only())
        );
        assert!(
            reg.find_by_filename("script.py")
                .is_some_and(|d| !d.single_quote_char_only())
        );
    }
}
