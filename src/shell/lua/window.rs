//! Lua `window` table: inspects and manipulates window layout and viewport from Lua.

use mlua::{Lua, Table, Value};

use crate::core::Dir;

use super::{active_context, editor_ref, mutate_editor};

pub(super) fn install_window_api(lua: &Lua, g: &Table) -> mlua::Result<()> {
    let window_table = lua.create_table()?;
    window_table.set(
        "height",
        lua.create_function(|lua, ()| {
            let ctx = active_context(lua)?;
            Ok(editor_ref(&ctx.cell).window().height)
        })?,
    )?;
    window_table.set(
        "top",
        lua.create_function(|lua, pos: Option<usize>| {
            let ctx = active_context(lua)?;
            match pos {
                None => Ok(Some(editor_ref(&ctx.cell).window().top)),
                Some(pos) => {
                    mutate_editor(&ctx.cell, |ed| ed.set_window_top(pos));
                    Ok(None)
                }
            }
        })?,
    )?;
    window_table.set(
        "split",
        lua.create_function(|lua, dir: String| {
            let dir = match dir.as_str() {
                "below" => Dir::Below,
                "right" => Dir::Right,
                _ => {
                    return Err(mlua::Error::RuntimeError(format!(
                        "invalid split direction: '{dir}' (expected 'below' or 'right')"
                    )));
                }
            };
            let ctx = active_context(lua)?;
            mutate_editor(&ctx.cell, |ed| ed.split_window(dir));
            Ok(())
        })?,
    )?;
    window_table.set(
        "focus",
        lua.create_function(|lua, action: Value| {
            let Value::String(action) = action else {
                return Err(mlua::Error::RuntimeError(
                    "window.focus expects 'next' or 'only'".to_owned(),
                ));
            };
            let action = action.to_str()?;
            let ctx = active_context(lua)?;
            match &*action {
                "next" => mutate_editor(&ctx.cell, |ed| ed.other_window()),
                "only" => mutate_editor(&ctx.cell, |ed| ed.delete_other_windows()),
                other => {
                    return Err(mlua::Error::RuntimeError(format!(
                        "invalid window focus action: '{other}' (expected 'next' or 'only')"
                    )));
                }
            }
            Ok(())
        })?,
    )?;
    g.set("window", window_table)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::core::{Config, Doc, Editor, Window};
    use crate::shell::lua::new_state;
    use crate::shell::lua::tests::script;

    #[test]
    fn api_window_layout_and_viewport() {
        let lua = new_state().unwrap();
        let ed = Editor::new(Config::default())
            .with_current_buffer(|b| b.with_text(Doc::from_bytes(b"line0\nline1\nline2")))
            .with_window(|w| Window {
                height: 12,
                point: 14,
                ..w
            });

        let (ed, res) = script(
            &lua,
            ed,
            r#"
            assert(window.height() == 12)
            assert(window.top() == 0)
            window.top(8)
            assert(window.top() == 6)

            window.split("below")
            window.split("right")
            window.focus("next")
            window.focus("only")
            "#,
        );
        res.unwrap();
        assert_eq!(ed.windows().leaf_count(), 1);
        assert_eq!(ed.window().top, 6);
    }

    #[test]
    fn api_window_rejects_invalid_arguments() {
        let lua = new_state().unwrap();
        let ed = Editor::default();
        let (ed, res) = script(&lua, ed, r#"window.split("up")"#);
        assert!(res.is_err());
        let (_, res) = script(&lua, ed, r#"window.focus("prev")"#);
        assert!(res.is_err());
    }
}
