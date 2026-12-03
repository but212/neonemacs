//! Lua `command`, `message`, and `run`: registers Lua commands and runs built-in or Lua commands by name.

use super::{COMMANDS, LuaContext, active_context, mutate_editor};
use std::rc::Rc;

use mlua::{Function, Lua, Table};

use crate::core::effect::Event;
use crate::core::{is_builtin, step};
use crate::shell::{perform_effects, with_editor_cell};

/// Most nested `run` calls allowed. A command that runs itself stops with an error here, before the native stack runs out.
const MAX_RUN_DEPTH: usize = 50;

pub(super) fn install_command_api(lua: &Lua, g: &Table) -> mlua::Result<()> {
    g.set(
        "command",
        lua.create_function(|lua, (name, f): (String, Function)| {
            if is_builtin(&name) {
                return Err(mlua::Error::RuntimeError(format!(
                    "{name} is a built-in command"
                )));
            }
            // Table writes can invoke Lua metamethods; release the app-data borrow first.
            let cell = Rc::clone(&active_context(lua)?.cell);
            lua.named_registry_value::<Table>(COMMANDS)?
                .set(name.clone(), f)?;
            mutate_editor(&cell, |ed| ed.register_command(&name));
            Ok(())
        })?,
    )?;
    g.set(
        "message",
        lua.create_function(|lua, msg: String| {
            let ctx = active_context(lua)?;
            mutate_editor(&ctx.cell, |ed| ed.set_message(msg));
            Ok(())
        })?,
    )?;
    g.set(
        "run",
        lua.create_function(|lua, name: String| {
            let (cell, probe) = {
                let ctx = active_context(lua)?;
                if ctx.depth.get() >= MAX_RUN_DEPTH {
                    return Err(mlua::Error::RuntimeError(format!(
                        "{name}: run nested too deeply"
                    )));
                }
                ctx.depth.set(ctx.depth.get() + 1);
                (
                    Rc::clone(&ctx.cell),
                    is_builtin(&name).then(|| Rc::clone(&ctx.probe)),
                )
            };
            let result = if let Some(probe) = probe {
                let effects = with_editor_cell(&cell, |ed| step(ed, Event::Run(name)));
                perform_effects(&cell, Some(lua), effects, &probe);
                Ok(())
            } else {
                call_lua(lua, &name)
            };
            if let Some(ctx) = lua.app_data_ref::<LuaContext>() {
                ctx.depth.set(ctx.depth.get().saturating_sub(1));
            }
            result
        })?,
    )?;
    Ok(())
}

/// Calls the Lua command `name`, which must have been defined with `command`.
pub fn call_lua(lua: &Lua, name: &str) -> mlua::Result<()> {
    let table: Table = lua.named_registry_value(COMMANDS)?;
    table.get::<Option<Function>>(name)?.map_or_else(
        || {
            Err(mlua::Error::RuntimeError(format!(
                "No command named {name}"
            )))
        },
        |f| f.call(()),
    )
}

#[cfg(test)]
mod tests {
    use super::COMMANDS;
    use crate::core::{Code, Config, Editor, Key, effect::Event, request_open, step};
    use crate::shell::lua::tests::script;
    use crate::shell::lua::{bootstrap, new_state};
    use crate::shell::{RecoveryPolicy, perform_all};
    use mlua::{Function, Table};
    use std::fs;

    #[test]
    fn api_command_and_run() {
        let lua = new_state().unwrap();
        let (ed, result) = script(
            &lua,
            Editor::new(Config::default()),
            r#"command("wide", function() set("fill-column", 33); run("undo") end)"#,
        );
        result.unwrap();
        let (ed, fx) = step(ed, Event::Run("wide".to_owned()));
        let ed = perform_all(ed, Some(&lua), fx, &RecoveryPolicy::Disabled);
        assert_eq!(ed.config().fill_column(), 33);
        let (ed, result) = script(&lua, ed, r#"command("undo", function() end)"#);
        assert!(result.is_err());
        let (_, result) = script(&lua, ed, r#"run("nope")"#);
        assert!(result.is_err());
    }

    #[test]
    fn command_registry_newindex_can_set_host_app_data() {
        let lua = new_state().unwrap();
        let commands: Table = lua.named_registry_value(COMMANDS).unwrap();
        let metatable = lua.create_table().unwrap();
        let newindex = lua
            .create_function(|lua, (table, key, value): (Table, String, Function)| {
                lua.set_app_data(true);
                table.raw_set(key, value)
            })
            .unwrap();
        metatable.raw_set("__newindex", newindex).unwrap();
        commands.set_metatable(Some(metatable)).unwrap();

        let (ed, result) = script(
            &lua,
            Editor::default(),
            r#"command("test-command", function() message("registered") end)"#,
        );
        result.unwrap();
        assert!(lua.app_data_ref::<bool>().is_some_and(|value| *value));
        let (ed, fx) = step(ed, Event::Run("test-command".to_owned()));
        let ed = perform_all(ed, Some(&lua), fx, &RecoveryPolicy::Disabled);
        assert_eq!(ed.message(), "registered");
    }

    #[test]
    fn run_from_lua_can_use_get_and_set() {
        let lua = new_state().unwrap();
        let (ed, result) = script(
            &lua,
            Editor::new(Config::default()),
            r#"command("inner", function() set("fill-column", 40) end)
               command("outer", function() run("inner"); assert(get("fill-column") == 40) end)"#,
        );
        result.unwrap();
        let (ed, fx) = step(ed, Event::Run("outer".to_owned()));
        let ed = perform_all(ed, Some(&lua), fx, &RecoveryPolicy::Disabled);
        assert_eq!(ed.message(), "");
        assert_eq!(ed.config().fill_column(), 40);
    }

    #[test]
    fn run_sequence_saves_before_quit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        fs::write(&path, b"abc").unwrap();
        let lua = new_state().unwrap();
        let ed = Editor::new(Config::default());
        let path_arg = ed.resolve_path(path.to_str().unwrap());
        let (ed, fx) = request_open(ed, path_arg, None, true, Vec::new());
        let ed = perform_all(ed, None, fx, &RecoveryPolicy::Disabled);
        let (ed, fx) = step(ed, Event::Key(Key::plain(Code::Char('x'))));
        let ed = perform_all(ed, None, fx, &RecoveryPolicy::Disabled);

        let (ed, result) = script(
            &lua,
            ed,
            r#"command("finish", function() run("save-buffer"); run("save-buffers-kill-emacs") end)"#,
        );
        result.unwrap();
        let (ed, fx) = step(ed, Event::Run("finish".to_owned()));
        let ed = perform_all(ed, Some(&lua), fx, &RecoveryPolicy::Disabled);
        assert!(ed.quit());
        assert_eq!(fs::read(&path).unwrap(), b"xabc");
    }

    #[test]
    fn reentrant_run_does_not_panic() {
        let lua = new_state().unwrap();
        let (ed, result) = script(
            &lua,
            Editor::new(Config::default()),
            r#"command("again", function() run("again") end)"#,
        );
        result.unwrap();
        let (ed, fx) = step(ed, Event::Run("again".to_owned()));
        let ed = perform_all(ed, Some(&lua), fx, &RecoveryPolicy::Disabled);
        assert_ne!(ed.message(), "");
        assert!(!ed.quit());
    }

    #[test]
    fn test_pruned_commands_unregistered() {
        let lua = new_state().unwrap();
        let ed = bootstrap(
            Editor::new(Config::default()),
            &lua,
            &RecoveryPolicy::Disabled,
        );
        let pruned = [
            "what-cursor-position",
            "what-line",
            "count-words",
            "count-words-region",
            "transpose-chars",
            "transpose-words",
            "open-line",
            "join-line",
            "delete-indentation",
            "just-one-space",
            "delete-horizontal-space",
            "delete-blank-lines",
            "upcase-region",
            "downcase-region",
            "kill-whole-line",
            "forward-sentence",
            "backward-sentence",
            "kill-sentence",
            "forward-paragraph",
            "backward-paragraph",
            "mark-paragraph",
            "comment-line",
        ];
        for cmd in pruned {
            assert!(
                !ed.commands().contains(cmd),
                "Command '{cmd}' should be pruned from registered commands"
            );
        }
    }

    #[test]
    fn lua_cannot_redefine_a_builtin_command() {
        let lua = new_state().unwrap();
        let ed = bootstrap(
            Editor::new(Config::default()),
            &lua,
            &RecoveryPolicy::Disabled,
        );
        let (ed, result) = script(&lua, ed, r#"command("forward-char", function() end)"#);
        assert!(result.is_err());
        assert!(!ed.commands().contains("forward-char"));
    }

    #[test]
    fn test_kill_line_and_exchange_point_and_mark_override_allowed() {
        let lua = new_state().unwrap();
        let ed = bootstrap(
            Editor::new(Config::default()),
            &lua,
            &RecoveryPolicy::Disabled,
        );

        // Unlike BUILTINS which are protected from Lua redefinition,
        // bundled text.lua commands can be cleanly overridden in user init.lua
        let (ed, res) = script(
            &lua,
            ed,
            r#"
            command("kill-line", function()
                message("custom kill-line")
            end)
            command("exchange-point-and-mark", function()
                message("custom exchange")
            end)
            run("kill-line")
            "#,
        );
        res.unwrap();
        assert_eq!(ed.message(), "custom kill-line");

        let (ed, res) = script(&lua, ed, r#"run("exchange-point-and-mark")"#);
        res.unwrap();
        assert_eq!(ed.message(), "custom exchange");
    }

    #[test]
    fn sequential_run_calls_restore_recursion_depth() {
        let lua = new_state().unwrap();
        let ed = bootstrap(
            Editor::new(Config::default()),
            &lua,
            &RecoveryPolicy::Disabled,
        );
        let (ed, res) = script(
            &lua,
            ed,
            r#"
            command("noop", function() end)
            for i = 1, 70 do
                run("noop")
            end
            message("ok")
            "#,
        );
        res.unwrap();
        assert_eq!(ed.message(), "ok");
    }
}
