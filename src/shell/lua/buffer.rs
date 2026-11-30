//! Lua `buffer` table: reads and edits the selected buffer from Lua.

use super::{active_cell, editor_ref, mutate_editor, text};
use mlua::{Lua, Table};
use neonemacs_core::{Doc, Editor, Unit, line_end, line_start};
use std::ops::ControlFlow;

fn is_word_unit(unit: Unit) -> bool {
    let Unit::Char(ch) = unit else { return false };
    if ch.is_ascii() {
        return ch.is_ascii_alphanumeric() || ch == '_';
    }
    !matches!(
        ch as u32,
        0x0080..=0x00BF | 0x00D7 | 0x00F7 | 0x2000..=0x206F | 0x2190..=0x27BF
            | 0x3000..=0x303F | 0xFF01..=0xFF0F | 0xFF1A..=0xFF20 | 0xFF3B..=0xFF40
            | 0xFF5B..=0xFF65
    )
}

/// Finds the next word, stopping at its far edge without copying document bytes into Lua.
fn word_range(doc: &Doc, pos: usize, backward: bool) -> Option<(usize, usize)> {
    let pos = doc.floor_boundary(pos);
    let mut word = None;
    let visit = |at, unit, len| {
        if is_word_unit(unit) {
            let end = at + len;
            word = Some(match word {
                None => (at, end),
                Some((_, last)) if backward => (at, last),
                Some((first, _)) => (first, end),
            });
        } else if word.is_some() {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    };
    let _ = if backward {
        doc.try_for_each_unit_rev(0..pos, visit)
    } else {
        doc.try_for_each_unit(pos..doc.total_bytes(), visit)
    }
    .expect("word scan range is on unit boundaries");
    word
}

enum CaseMode {
    Up,
    Down,
    Cap,
}

impl CaseMode {
    fn parse(mode: &str) -> mlua::Result<Self> {
        match mode {
            "up" => Ok(Self::Up),
            "down" => Ok(Self::Down),
            "cap" => Ok(Self::Cap),
            _ => Err(mlua::Error::RuntimeError(format!(
                "invalid case mode: {mode}"
            ))),
        }
    }
}

/// Converts valid UTF-8 chunks, preserving raw non-UTF-8 bytes.
fn convert_utf8_case(mode: CaseMode, bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut first_char = true;
    let mut buf = [0u8; 4];
    for chunk in bytes.utf8_chunks() {
        let valid = chunk.valid();
        match mode {
            CaseMode::Up => out.extend_from_slice(valid.to_uppercase().as_bytes()),
            CaseMode::Down => out.extend_from_slice(valid.to_lowercase().as_bytes()),
            CaseMode::Cap => {
                for ch in valid.chars() {
                    if first_char {
                        first_char = false;
                        for u in ch.to_uppercase() {
                            out.extend_from_slice(u.encode_utf8(&mut buf).as_bytes());
                        }
                    } else {
                        for l in ch.to_lowercase() {
                            out.extend_from_slice(l.encode_utf8(&mut buf).as_bytes());
                        }
                    }
                }
            }
        }
        out.extend_from_slice(chunk.invalid());
    }
    out
}

fn transform_word_case(ed: Editor, mode: CaseMode) -> Editor {
    let doc = ed.buffer().text();
    let Some((start, end)) = word_range(doc, ed.window().point, false) else {
        return ed;
    };
    let bytes = crate::core::doc_range_bytes(doc, start..end);
    let converted = convert_utf8_case(mode, &bytes);
    if bytes == converted {
        return ed.move_point(end);
    }
    let (ed, applied) = ed.replace_range(start, end, &converted);
    if applied {
        ed.move_point(start + converted.len())
    } else {
        ed
    }
}

#[allow(clippy::too_many_lines)]
pub(super) fn install_buffer_api(lua: &Lua, g: &Table) -> mlua::Result<()> {
    let buffer_table = lua.create_table()?;
    buffer_table.set(
        "point",
        lua.create_function(|lua, ()| {
            let cell = active_cell(lua)?;
            Ok(editor_ref(&cell).window().point)
        })?,
    )?;
    buffer_table.set(
        "set_point",
        lua.create_function(|lua, pos: usize| {
            let cell = active_cell(lua)?;
            mutate_editor(&cell, |ed| ed.move_point(pos));
            Ok(())
        })?,
    )?;
    buffer_table.set(
        "len",
        lua.create_function(|lua, ()| {
            let cell = active_cell(lua)?;
            Ok(editor_ref(&cell).buffer().text().total_bytes())
        })?,
    )?;
    buffer_table.set(
        "get_text",
        lua.create_function(|lua, (start, end): (Option<usize>, Option<usize>)| {
            let cell = active_cell(lua)?;
            let bytes = {
                let ed = editor_ref(&cell);
                neonemacs_core::doc_range_bytes(
                    ed.buffer().text(),
                    start.unwrap_or(0)..end.unwrap_or(usize::MAX),
                )
            };
            lua.create_string(&bytes)
        })?,
    )?;
    buffer_table.set(
        "line_start",
        lua.create_function(|lua, pos: usize| {
            let cell = active_cell(lua)?;
            Ok(line_start(editor_ref(&cell).buffer().text(), pos))
        })?,
    )?;
    buffer_table.set(
        "line_end",
        lua.create_function(|lua, pos: usize| {
            let cell = active_cell(lua)?;
            Ok(line_end(editor_ref(&cell).buffer().text(), pos))
        })?,
    )?;
    buffer_table.set(
        "word_range",
        lua.create_function(|lua, (pos, backward): (usize, bool)| {
            let cell = active_cell(lua)?;
            let word = word_range(editor_ref(&cell).buffer().text(), pos, backward);
            Ok(word.map_or((None, None), |(start, end)| (Some(start), Some(end))))
        })?,
    )?;
    buffer_table.set(
        "width",
        lua.create_function(|lua, s: mlua::LuaString| {
            let cell = active_cell(lua)?;
            let m = editor_ref(&cell).config().metrics();
            let bytes = s.as_bytes();
            Ok(crate::core::width::bytes_width(&bytes, m))
        })?,
    )?;
    buffer_table.set(
        "insert",
        lua.create_function(|lua, (pos, text): (usize, mlua::LuaString)| {
            let cell = active_cell(lua)?;
            let bytes = text.as_bytes();
            mutate_editor(&cell, |ed| ed.insert_at(pos, &bytes));
            Ok(())
        })?,
    )?;
    buffer_table.set(
        "delete",
        lua.create_function(|lua, (start, end): (usize, usize)| {
            let cell = active_cell(lua)?;
            mutate_editor(&cell, |ed| ed.delete_only(start, end));
            Ok(())
        })?,
    )?;
    buffer_table.set(
        "kill",
        lua.create_function(|lua, (start, end): (usize, usize)| {
            let cell = active_cell(lua)?;
            mutate_editor(&cell, |ed| ed.kill_range(start, end));
            Ok(())
        })?,
    )?;
    buffer_table.set(
        "replace",
        lua.create_function(|lua, (start, end, text): (usize, usize, mlua::LuaString)| {
            let cell = active_cell(lua)?;
            let bytes = text.as_bytes();
            let applied =
                crate::shell::with_editor_cell(&cell, |ed| ed.replace_range(start, end, &bytes));
            Ok(applied)
        })?,
    )?;
    buffer_table.set(
        "transform_word_case",
        lua.create_function(|lua, mode: String| {
            let mode = CaseMode::parse(&mode)?;
            let cell = active_cell(lua)?;
            mutate_editor(&cell, |ed| transform_word_case(ed, mode));
            Ok(())
        })?,
    )?;
    buffer_table.set(
        "mark",
        lua.create_function(|lua, ()| {
            let cell = active_cell(lua)?;
            Ok(editor_ref(&cell).buffer().mark())
        })?,
    )?;
    buffer_table.set(
        "mark_active",
        lua.create_function(|lua, ()| {
            let cell = active_cell(lua)?;
            Ok(editor_ref(&cell).buffer().mark_active())
        })?,
    )?;
    buffer_table.set(
        "set_mark",
        lua.create_function(|lua, pos: Option<usize>| {
            let cell = active_cell(lua)?;
            mutate_editor(&cell, |ed| ed.with_current_buffer(|b| b.set_mark(pos)));
            Ok(())
        })?,
    )?;
    buffer_table.set(
        "fill_paragraph",
        lua.create_function(|lua, ()| {
            let cell = active_cell(lua)?;
            mutate_editor(&cell, text::fill_paragraph);
            Ok(())
        })?,
    )?;
    buffer_table.set(
        "comment_dwim",
        lua.create_function(|lua, ()| {
            let cell = active_cell(lua)?;
            mutate_editor(&cell, text::comment_dwim);
            Ok(())
        })?,
    )?;
    g.set("buffer", buffer_table)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::core::Config;
    use crate::core::Editor;
    use crate::shell::lua::tests::script;
    use crate::shell::lua::{bootstrap, new_state};

    #[test]
    fn invalid_case_mode_is_rejected_even_without_a_word() {
        let lua = new_state().unwrap();
        let (ed, result) = script(&lua, Editor::default(), "buffer.transform_word_case('bad')");
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("invalid case mode: bad")
        );
        assert_eq!(ed.buffer().text().total_bytes(), 0);
    }

    #[test]
    fn set_mark_and_query_from_lua_manage_active_region() {
        let lua = new_state().unwrap();
        let ed = Editor::new(Config::default())
            .with_current_buffer(|b| b.with_text(crate::core::Doc::from_bytes(b"hello world")));
        assert_eq!(ed.buffer().mark(), None);

        let (ed, res) = script(&lua, ed, "buffer.set_mark(5)");
        res.unwrap();
        assert!(ed.buffer().mark_active());
        assert_eq!(ed.buffer().mark(), Some(5));

        let (ed, res) = script(
            &lua,
            ed,
            r#"
            assert(buffer.mark() == 5, "mark should be 5")
            assert(buffer.mark_active() == true, "mark_active should be true")
            buffer.set_mark(nil)
            assert(buffer.mark_active() == false, "mark_active should be false")
        "#,
        );
        res.unwrap();
        assert!(!ed.buffer().mark_active());
        assert_eq!(ed.buffer().mark(), None);

        let (ed, res) = script(
            &lua,
            ed.with_current_buffer(|b| b.set_mark(Some(3)).deactivate_mark()),
            r#"
            assert(buffer.mark() == 3)
            assert(buffer.mark_active() == false)
            "#,
        );
        res.unwrap();
        assert_eq!(ed.buffer().mark(), Some(3));
        assert!(!ed.buffer().mark_active());
    }

    #[test]
    fn buffer_width_matches_bytes_width_for_raw_utf8_bytes() {
        let lua = new_state().unwrap();
        let ed = Editor::new(Config::default());
        let (_, res) = script(
            &lua,
            ed,
            r#"
            assert(buffer.width(string.char(0x85)) == 3)
            assert(buffer.width(string.char(0xF0, 0x9F)) == 4)
            "#,
        );
        res.unwrap();
    }

    #[test]
    fn set_mark_snaps_to_unit_boundary() {
        let lua = new_state().unwrap();
        let ed = Editor::new(Config::default())
            .with_current_buffer(|b| b.with_text(crate::core::Doc::from_bytes("가".as_bytes())));
        let (ed, res) = script(&lua, ed, "buffer.set_mark(1)");
        res.unwrap();
        assert_eq!(ed.buffer().mark(), Some(0));

        let (ed, res) = script(&lua, ed, "buffer.set_mark(999)");
        res.unwrap();
        assert_eq!(ed.buffer().mark(), Some(3));
    }

    #[test]
    fn get_text_preserves_byte_ranges_inside_utf8_units() {
        let lua = new_state().unwrap();
        let ed = Editor::new(Config::default())
            .with_current_buffer(|b| b.with_text(crate::core::Doc::from_bytes("é가".as_bytes())));
        let (_, result) = script(
            &lua,
            ed,
            r#"
            assert(buffer.get_text(1, 1) == "")
            assert(buffer.get_text(1, 0) == "")
            assert(buffer.get_text(1, 2) == string.char(0xA9))
            assert(buffer.get_text(1, 3) == string.char(0xA9, 0xEA))
            assert(buffer.get_text(4, 99) == string.char(0x80))
            "#,
        );
        result.unwrap();
    }

    #[test]
    fn api_buffer_inspection_and_mutation() {
        let lua = new_state().unwrap();
        let ed = Editor::new(Config::default());
        let (ed, id) = ed.add_buffer(
            "test",
            crate::core::Doc::from_bytes(b"hello world\nline two"),
            crate::core::Backing::None,
        );
        let ed = ed.with_window(|w| crate::core::Window {
            buffer: id,
            point: 0,
            ..w
        });

        let (ed, result) = script(
            &lua,
            ed,
            r#"
            assert(buffer.len() == 20)
            assert(buffer.point() == 0)
            assert(buffer.get_text() == "hello world\nline two")
            assert(buffer.get_text(0, 5) == "hello")
            assert(buffer.line_start(3) == 0)
            assert(buffer.line_end(3) == 11)
            assert(buffer.line_start(15) == 12)
            assert(buffer.width("가나") == 4)

            buffer.set_point(5)
            assert(buffer.point() == 5)

            buffer.insert(5, " beautiful")
            assert(buffer.get_text(0, 21) == "hello beautiful world")

            buffer.delete(5, 15)
            assert(buffer.get_text(0, 11) == "hello world")

            buffer.replace(0, 5, "hi")
            assert(buffer.get_text(0, 8) == "hi world")

            buffer.kill(0, 3)
            assert(buffer.get_text(0, 5) == "world")
        "#,
        );
        result.unwrap();
        assert_eq!(
            ed.kill_ring().entries(),
            &[neonemacs::core::Doc::from_bytes(b"hi ")]
        );
    }

    #[test]
    fn comment_prefix_message_and_command_sync() {
        let lua = new_state().unwrap();
        let ed = bootstrap(Editor::new(Config::default()), &lua);
        let (ed, id) = ed.add_buffer(
            "main.rs",
            crate::core::Doc::default(),
            crate::core::Backing::None,
        );
        let ed = ed.with_window(|w| crate::core::Window { buffer: id, ..w });

        // message FFI
        let (ed, res) = script(&lua, ed, r#"message("hello from lua")"#);
        res.unwrap();
        assert_eq!(ed.message(), "hello from lua");

        // command sync into Editor::commands
        let (ed, res) = script(&lua, ed, r#"command("my-test-lua-cmd", function() end)"#);
        res.unwrap();
        assert!(ed.commands().contains("my-test-lua-cmd"));
    }

    #[test]
    fn test_count_lines_ffi_removed() {
        let lua = new_state().unwrap();
        let ed = bootstrap(Editor::new(Config::default()), &lua);
        let (_ed, res) = script(
            &lua,
            ed,
            r#"
            assert(buffer.count_lines == nil, "buffer.count_lines FFI should not exist")
            "#,
        );
        res.unwrap();
    }

    #[test]
    fn replace_is_single_undo_step_and_word_case_commands_work() {
        use crate::core::Doc;
        use crate::core::effect::Event;
        use crate::shell::handle;

        let lua = new_state().unwrap();
        let ed = bootstrap(Editor::new(Config::default()), &lua);
        let ed =
            ed.with_current_buffer(|b| b.with_text(Doc::from_bytes("  café BAR baz".as_bytes())));
        let ed = ed.with_window(|w| crate::core::Window { point: 0, ..w });

        // M-u: skips leading spaces, upcases "café" -> "CAFÉ", moves point to end of word
        let ed = handle(ed, Some(&lua), Event::Run("upcase-word".to_owned()));
        assert_eq!(
            *ed.buffer().text(),
            Doc::from_bytes("  CAFÉ BAR baz".as_bytes())
        );
        assert_eq!(ed.window().point, 7);

        // Single undo restores the entire word in one step
        let (ed, _) = ed.undo(Vec::new());
        assert_eq!(
            *ed.buffer().text(),
            Doc::from_bytes("  café BAR baz".as_bytes())
        );

        // M-l on "BAR"
        let ed = ed.with_window(|w| crate::core::Window { point: 8, ..w });
        let ed = handle(ed, Some(&lua), Event::Run("downcase-word".to_owned()));
        assert_eq!(
            *ed.buffer().text(),
            Doc::from_bytes("  café bar baz".as_bytes())
        );
        assert_eq!(ed.window().point, 11);

        // M-c from middle of "baz" (at 'a')
        let ed = ed.with_window(|w| crate::core::Window { point: 13, ..w });
        let ed = handle(ed, Some(&lua), Event::Run("capitalize-word".to_owned()));
        assert_eq!(
            *ed.buffer().text(),
            Doc::from_bytes("  café bar bAz".as_bytes())
        );
        assert_eq!(ed.window().point, 15);
    }

    #[test]
    fn upcase_word_handles_a_word_larger_than_the_lua_heap() {
        use crate::core::{Doc, effect::Event};
        use crate::shell::handle;

        let lua = new_state().unwrap();
        let len = 17 << 20;
        let doc = Doc::from_bytes(&vec![b'a'; len]);
        let ed = bootstrap(Editor::default(), &lua).with_current_buffer(|b| b.with_text(doc));
        let ed = handle(ed, Some(&lua), Event::Run("upcase-word".to_owned()));
        assert_eq!(ed.message(), "");
        assert_eq!(ed.window().point, len);
        assert_eq!(*ed.buffer().text(), Doc::from_bytes(&vec![b'A'; len]));
    }

    #[test]
    fn word_case_commands_respect_read_only_and_buffer_end() {
        use crate::core::Doc;
        use crate::core::effect::Event;
        use crate::shell::handle;

        let lua = new_state().unwrap();
        let ed = bootstrap(Editor::new(Config::default()), &lua);
        let ed = ed.with_current_buffer(|b| {
            b.with_text(Doc::from_bytes(b"hello   "))
                .set_view_only(true)
        });
        let ed = ed.with_window(|w| crate::core::Window { point: 0, ..w });

        let ed = handle(ed, Some(&lua), Event::Run("upcase-word".to_owned()));
        assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"hello   "));
        assert_eq!(ed.window().point, 0);
        assert_eq!(ed.message(), "Buffer is read-only");

        // Writable buffer at trailing whitespace -> no-op
        let ed = ed.with_current_buffer(|b| b.set_view_only(false));
        let ed = ed.with_window(|w| crate::core::Window { point: 5, ..w });
        let ed = handle(ed, Some(&lua), Event::Run("upcase-word".to_owned()));
        assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"hello   "));
        assert_eq!(ed.window().point, 5);
    }
}
