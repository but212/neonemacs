//! Lua `buffer` table: reads and edits the selected buffer from Lua.

use mlua::{FromLua, IntoLuaMulti, Lua, MultiValue, Table};

use crate::core::{doc_range_bytes, line_at, line_end, line_start, width::bytes_width, word_range};
use crate::shell::with_editor_cell;

use super::{active_context, editor_ref, mutate_editor};

#[allow(clippy::too_many_lines)]
pub(super) fn install_buffer_api(lua: &Lua, g: &Table) -> mlua::Result<()> {
    let buffer_table = lua.create_table()?;
    buffer_table.set(
        "point",
        lua.create_function(|lua, pos: Option<usize>| {
            let ctx = active_context(lua)?;
            match pos {
                None => Ok(Some(editor_ref(&ctx.cell).window().point)),
                Some(pos) => {
                    mutate_editor(&ctx.cell, |ed| ed.move_point(pos));
                    Ok(None)
                }
            }
        })?,
    )?;
    buffer_table.set(
        "mark",
        lua.create_function(|lua, args: MultiValue| {
            let ctx = active_context(lua)?;
            let mut it = args.into_iter();
            match it.next() {
                None => {
                    let ed = editor_ref(&ctx.cell);
                    let buf = ed.buffer();
                    (buf.mark(), buf.mark_active()).into_lua_multi(lua)
                }
                Some(val) => {
                    let pos = Option::<usize>::from_lua(val, lua)?;
                    mutate_editor(&ctx.cell, |ed| ed.set_mark(pos));
                    Ok(MultiValue::new())
                }
            }
        })?,
    )?;
    buffer_table.set(
        "len",
        lua.create_function(|lua, ()| {
            let ctx = active_context(lua)?;
            Ok(editor_ref(&ctx.cell).buffer().text().total_bytes())
        })?,
    )?;
    buffer_table.set(
        "text",
        lua.create_function(|lua, (start, end): (Option<usize>, Option<usize>)| {
            // Lua string allocation can run GC callbacks that need app-data access.
            let bytes = {
                let ctx = active_context(lua)?;
                let ed = editor_ref(&ctx.cell);
                doc_range_bytes(
                    ed.buffer().text(),
                    start.unwrap_or(0)..end.unwrap_or(usize::MAX),
                )
            };
            lua.create_string(&bytes)
        })?,
    )?;
    buffer_table.set(
        "line",
        lua.create_function(|lua, pos: usize| {
            let ctx = active_context(lua)?;
            let ed = editor_ref(&ctx.cell);
            let doc = ed.buffer().text();
            Ok((line_at(doc, pos), line_start(doc, pos), line_end(doc, pos)))
        })?,
    )?;
    buffer_table.set(
        "line_offset",
        lua.create_function(|lua, line: usize| {
            let ctx = active_context(lua)?;
            let ed = editor_ref(&ctx.cell);
            let doc = ed.buffer().text();
            let clamped = line.min(doc.total_lines().saturating_sub(1));
            Ok(doc.line_to_offset(clamped).expect("clamped < total_lines"))
        })?,
    )?;
    buffer_table.set(
        "word_range",
        lua.create_function(|lua, (pos, backward): (usize, bool)| {
            let ctx = active_context(lua)?;
            let word = word_range(editor_ref(&ctx.cell).buffer().text(), pos, backward);
            Ok(word.map_or((None, None), |(start, end)| (Some(start), Some(end))))
        })?,
    )?;
    buffer_table.set(
        "width",
        lua.create_function(|lua, s: mlua::LuaString| {
            let ctx = active_context(lua)?;
            let m = editor_ref(&ctx.cell).config().metrics();
            let bytes = s.as_bytes();
            Ok(bytes_width(&bytes, m))
        })?,
    )?;
    buffer_table.set(
        "replace",
        lua.create_function(|lua, (start, end, text): (usize, usize, mlua::LuaString)| {
            let ctx = active_context(lua)?;
            let bytes = text.as_bytes();
            let applied = with_editor_cell(&ctx.cell, |ed| ed.replace_range(start, end, &bytes));
            Ok(applied)
        })?,
    )?;
    buffer_table.set(
        "kill",
        lua.create_function(|lua, (start, end): (usize, usize)| {
            let ctx = active_context(lua)?;
            mutate_editor(&ctx.cell, |ed| ed.kill_range(start, end));
            Ok(())
        })?,
    )?;
    buffer_table.set(
        "view_only",
        lua.create_function(|lua, on: Option<bool>| {
            let ctx = active_context(lua)?;
            match on {
                None => Ok(Some(editor_ref(&ctx.cell).buffer().view_only())),
                Some(on) => {
                    mutate_editor(&ctx.cell, |ed| ed.set_view_only(on));
                    Ok(None)
                }
            }
        })?,
    )?;
    buffer_table.set(
        "char_step",
        lua.create_function(|lua, (pos, delta): (usize, isize)| {
            let ctx = active_context(lua)?;
            let ed = editor_ref(&ctx.cell);
            let doc = ed.buffer().text();
            let total = doc.total_bytes();
            let mut p = doc.floor_boundary(pos.min(total));
            if delta > 0 {
                for _ in 0..delta {
                    if p >= total {
                        break;
                    }
                    p = doc.next_boundary(p);
                }
            } else if delta < 0 {
                for _ in 0..delta.unsigned_abs() {
                    if p == 0 {
                        break;
                    }
                    p = doc.prev_boundary(p);
                }
            }
            Ok(p)
        })?,
    )?;
    buffer_table.set(
        "copy",
        lua.create_function(|lua, (start, end): (usize, usize)| {
            let ctx = active_context(lua)?;
            mutate_editor(&ctx.cell, |ed| ed.copy_range(start, end));
            Ok(())
        })?,
    )?;
    buffer_table.set(
        "info",
        lua.create_function(|lua, ()| {
            let (name, path, modified, eol, view_only) = {
                let ctx = active_context(lua)?;
                let ed = editor_ref(&ctx.cell);
                let buf = ed.buffer();
                (
                    buf.name().to_owned(),
                    buf.file_path().map(str::to_owned),
                    buf.modified(),
                    buf.eol().label(),
                    buf.view_only(),
                )
            };
            let t = lua.create_table()?;
            t.set("name", name)?;
            t.set("path", path)?;
            t.set("modified", modified)?;
            t.set("eol", eol)?;
            t.set("view_only", view_only)?;
            Ok(t)
        })?,
    )?;
    buffer_table.set(
        "list",
        lua.create_function(|lua, ()| {
            let names: Vec<String> = {
                let ctx = active_context(lua)?;
                editor_ref(&ctx.cell)
                    .buffers()
                    .iter()
                    .map(|b| b.name().to_owned())
                    .collect()
            };
            lua.create_sequence_from(names)
        })?,
    )?;
    buffer_table.set(
        "switch",
        lua.create_function(|lua, name: String| {
            if name.is_empty() {
                return Err(mlua::Error::RuntimeError(
                    "buffer name cannot be empty".to_owned(),
                ));
            }
            let ctx = active_context(lua)?;
            mutate_editor(&ctx.cell, |ed| ed.switch_to_named(&name));
            Ok(())
        })?,
    )?;
    g.set("buffer", buffer_table)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::core::effect::Event;
    use crate::core::{Backing, Config, Doc, Editor, Window};
    use crate::shell::lua::new_state;
    use crate::shell::lua::tests::{bootstrapped, perform_event, script};

    #[test]
    fn set_mark_and_query_from_lua_manage_active_region() {
        let lua = new_state().unwrap();
        let ed = Editor::new(Config::default())
            .with_current_buffer(|b| b.with_text(Doc::from_bytes(b"hello world")));
        assert_eq!(ed.buffer().mark(), None);

        let (ed, res) = script(&lua, ed, "buffer.mark(5)");
        res.unwrap();
        assert!(ed.buffer().mark_active());
        assert_eq!(ed.buffer().mark(), Some(5));

        let (ed, res) = script(
            &lua,
            ed,
            r#"
            local m, active = buffer.mark()
            assert(m == 5, "mark should be 5")
            assert(active == true, "mark should be active")
            buffer.mark(nil)
            local m2, active2 = buffer.mark()
            assert(m2 == nil and active2 == false, "mark should be cleared")
        "#,
        );
        res.unwrap();
        assert!(!ed.buffer().mark_active());
        assert_eq!(ed.buffer().mark(), None);

        let (ed, res) = script(
            &lua,
            ed.with_current_buffer(|b| b.set_mark(Some(3)).deactivate_mark()),
            r"
            local m, active = buffer.mark()
            assert(m == 3)
            assert(active == false)
            ",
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
            r"
            assert(buffer.width(string.char(0x85)) == 3)
            assert(buffer.width(string.char(0xF0, 0x9F)) == 4)
            ",
        );
        res.unwrap();
    }

    #[test]
    fn set_mark_snaps_to_unit_boundary_without_moving_window() {
        let lua = new_state().unwrap();
        let ed = Editor::new(Config::default())
            .with_current_buffer(|b| b.with_text(Doc::from_bytes("가".as_bytes())))
            .with_window(|w| Window {
                point: 3,
                top: 3,
                ..w
            });
        let window = *ed.window();
        let (ed, res) = script(&lua, ed, "buffer.mark(1)");
        res.unwrap();
        assert_eq!(ed.buffer().mark(), Some(0));
        assert_eq!(*ed.window(), window);

        let (ed, res) = script(&lua, ed, "buffer.mark(999)");
        res.unwrap();
        assert_eq!(ed.buffer().mark(), Some(3));
    }

    #[test]
    fn get_text_preserves_byte_ranges_inside_utf8_units() {
        let lua = new_state().unwrap();
        let ed = Editor::new(Config::default())
            .with_current_buffer(|b| b.with_text(Doc::from_bytes("é가".as_bytes())));
        let (_, result) = script(
            &lua,
            ed,
            r#"
            assert(buffer.text(1, 1) == "")
            assert(buffer.text(1, 0) == "")
            assert(buffer.text(1, 2) == string.char(0xA9))
            assert(buffer.text(1, 3) == string.char(0xA9, 0xEA))
            assert(buffer.text(4, 99) == string.char(0x80))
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
            Doc::from_bytes(b"hello world\nline two"),
            Backing::None,
        );
        let ed = ed.with_window(|w| Window {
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
            assert(buffer.text() == "hello world\nline two")
            assert(buffer.text(0, 5) == "hello")
            local l0, s0, e0 = buffer.line(3)
            assert(l0 == 0 and s0 == 0 and e0 == 11)
            local l1, s1, e1 = buffer.line(15)
            assert(l1 == 1 and s1 == 12 and e1 == 20)
            assert(buffer.line_offset(0) == 0)
            assert(buffer.line_offset(1) == 12)
            assert(buffer.line_offset(99) == 12)
            assert(buffer.width("가나") == 4)
            assert(buffer.view_only() == false)
            buffer.view_only(true)
            assert(buffer.view_only() == true)
            buffer.view_only(false)

            buffer.point(5)
            assert(buffer.point() == 5)

            assert(buffer.replace(5, 5, " beautiful") == true)
            assert(buffer.text(0, 21) == "hello beautiful world")

            assert(buffer.replace(5, 15, "") == true)
            assert(buffer.text(0, 11) == "hello world")

            assert(buffer.replace(0, 5, "hi") == true)
            assert(buffer.text(0, 8) == "hi world")

            buffer.kill(0, 3)
            assert(buffer.text(0, 5) == "world")
        "#,
        );
        result.unwrap();
        assert_eq!(ed.kill_ring().entries(), &[Doc::from_bytes(b"hi ")]);
    }

    #[test]
    fn comment_prefix_message_and_command_sync() {
        let (lua, ed) = bootstrapped();
        let (ed, id) = ed.add_buffer("main.rs", Doc::default(), Backing::None);
        let ed = ed.with_window(|w| Window { buffer: id, ..w });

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
        let (lua, ed) = bootstrapped();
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
        let (lua, ed) = bootstrapped();
        let ed =
            ed.with_current_buffer(|b| b.with_text(Doc::from_bytes("  café BAR baz".as_bytes())));
        let ed = ed.with_window(|w| Window { point: 0, ..w });

        // M-u: skips leading spaces, upcases "café" -> "CAFÉ", moves point to end of word
        let ed = perform_event(ed, Some(&lua), Event::Run("upcase-word".to_owned()));
        assert_eq!(
            *ed.buffer().text(),
            Doc::from_bytes("  CAFÉ BAR baz".as_bytes())
        );
        assert_eq!(ed.window().point, 7);

        // Single undo restores the entire word in one step
        let ed = perform_event(ed, Some(&lua), Event::Run("undo".to_owned()));
        assert_eq!(
            *ed.buffer().text(),
            Doc::from_bytes("  café BAR baz".as_bytes())
        );

        // M-l on "BAR"
        let ed = ed.with_window(|w| Window { point: 8, ..w });
        let ed = perform_event(ed, Some(&lua), Event::Run("downcase-word".to_owned()));
        assert_eq!(
            *ed.buffer().text(),
            Doc::from_bytes("  café bar baz".as_bytes())
        );
        assert_eq!(ed.window().point, 11);

        // M-c from middle of "baz" (at 'a')
        let ed = ed.with_window(|w| Window { point: 13, ..w });
        let ed = perform_event(ed, Some(&lua), Event::Run("capitalize-word".to_owned()));
        assert_eq!(
            *ed.buffer().text(),
            Doc::from_bytes("  café bar bAz".as_bytes())
        );
        assert_eq!(ed.window().point, 15);
    }

    #[test]
    fn upcase_word_handles_a_word_larger_than_the_lua_heap() {
        let (lua, ed) = bootstrapped();
        let len = 17 << 20;
        let doc = Doc::from_bytes(&vec![b'a'; len]);
        let ed = ed.with_current_buffer(|b| b.with_text(doc));
        let ed = perform_event(ed, Some(&lua), Event::Run("upcase-word".to_owned()));
        assert_eq!(ed.message(), "");
        assert_eq!(ed.window().point, len);
        assert_eq!(*ed.buffer().text(), Doc::from_bytes(&vec![b'A'; len]));
    }

    #[test]
    fn word_case_commands_respect_read_only_and_buffer_end() {
        let (lua, ed) = bootstrapped();
        let ed = ed.with_current_buffer(|b| {
            b.with_text(Doc::from_bytes(b"hello   "))
                .set_view_only(true)
        });
        let ed = ed.with_window(|w| Window { point: 0, ..w });

        let ed = perform_event(ed, Some(&lua), Event::Run("upcase-word".to_owned()));
        assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"hello   "));
        assert_eq!(ed.window().point, 0);
        assert_eq!(ed.message(), "Buffer is read-only");

        // Writable buffer at trailing whitespace -> no-op
        let ed = ed.with_current_buffer(|b| b.set_view_only(false));
        let ed = ed.with_window(|w| Window { point: 5, ..w });
        let ed = perform_event(ed, Some(&lua), Event::Run("upcase-word".to_owned()));
        assert_eq!(*ed.buffer().text(), Doc::from_bytes(b"hello   "));
        assert_eq!(ed.window().point, 5);
    }

    #[test]
    fn api_tier1_char_step_copy_info_list_and_switch() {
        let lua = new_state().unwrap();
        let mut bytes = b"a".to_vec();
        bytes.extend_from_slice("가".as_bytes());
        bytes.push(0xFF);
        bytes.push(b'b');
        let ed = Editor::new(Config::default())
            .with_current_buffer(|b| b.with_text(Doc::from_bytes(&bytes)).mark_clean());

        let (ed, res) = script(
            &lua,
            ed,
            r#"
            -- char_step respects UTF-8 and raw bytes
            assert(buffer.char_step(0, 1) == 1)
            assert(buffer.char_step(1, 1) == 4)
            assert(buffer.char_step(4, 1) == 5)
            assert(buffer.char_step(5, 1) == 6)
            assert(buffer.char_step(6, 1) == 6)
            assert(buffer.char_step(4, -1) == 1)
            assert(buffer.char_step(2, 0) == 1)
            assert(buffer.char_step(0, -1) == 0)

            -- copy pushes to kill ring without deleting
            local before = buffer.text()
            buffer.copy(1, 4)
            assert(buffer.text() == before)

            -- info returns current buffer metadata
            local info = buffer.info()
            assert(info.name == "*scratch*")
            assert(info.path == nil)
            assert(info.modified == false)
            assert(info.eol == "LF")
            assert(info.view_only == false)

            -- switch creates/focuses buffer and list reports all buffers
            buffer.switch("notes")
            assert(buffer.info().name == "notes")
            local list = buffer.list()
            assert(#list == 2)
            assert(list[1] == "*scratch*" and list[2] == "notes")
            buffer.switch("*scratch*")
            assert(buffer.info().name == "*scratch*")
            "#,
        );
        res.unwrap();
        assert_eq!(
            ed.kill_ring().entries(),
            &[Doc::from_bytes("가".as_bytes())]
        );

        let (_, res) = script(&lua, ed, r#"buffer.switch("")"#);
        assert!(res.is_err());
    }
}
