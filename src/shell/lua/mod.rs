//! Lua extension API (§12, R4). Exposes `bind`, `unbind`, `key_alias`, `key_unalias`,
//! `command`, `message`, `run`, `get`, `set`, `syntax`, and `buffer`.
//!
//! API functions are created once in [`new_state`], republished before each invocation, and
//! reach the active editor through `LuaContext` stored in Lua `app_data` during `with_api`.
//!
//! Each submodule installs one group of functions into the Lua globals.

mod buffer;
mod command;
mod settings;
mod syntax;
#[cfg(test)]
pub(crate) mod tests;
mod window;

use crate::core::Editor;
use crate::shell::{RecoveryPolicy, run_source, with_editor_cell};
use buffer::install_buffer_api;
use command::install_command_api;
use mlua::{AppDataRef, HookTriggers, Lua, LuaOptions, StdLib, VmState};
use settings::install_settings_api;
use std::cell::{Cell, Ref, RefCell};
use std::rc::Rc;
use syntax::install_syntax_api;
use window::install_window_api;

pub(crate) use command::call_lua;

/// Registry key holding the commands defined with `command`.
const COMMANDS: &str = "neonemacs_commands";
const EDITOR_API: &str = "neonemacs_api";

/// Hard memory cap for the embedded Lua runtime (16 MiB).
const LUA_MEMORY_LIMIT: usize = 16 * 1024 * 1024;

/// VM instruction interval for the execution budget hook.
const HOOK_STEP_INTERVAL: u32 = 10_000;

/// Maximum hook ticks allowed per [`with_api`] invocation (5,000,000 instructions).
const MAX_HOOK_TICKS: usize = 500;

/// Active editor state bound into Lua `app_data` during [`with_api`].
pub(super) struct LuaContext {
    pub(super) cell: Rc<RefCell<Option<Editor>>>,
    pub(super) depth: Cell<usize>,
    pub(super) probe: RecoveryPolicy,
    hook_ticks: Cell<usize>,
}

/// The default extended keymap bundled into the binary (§3, §12).
const BUNDLED_KEYMAP: &str = include_str!("keymap.lua");

/// All bundled scripts loaded during bootstrap, in evaluation order.
pub const BUNDLED_SCRIPTS: &[(&str, &str)] = &[
    ("syntax.lua", include_str!("syntax.lua")),
    ("text.lua", include_str!("text.lua")),
    ("keymap.lua", BUNDLED_KEYMAP),
];

/// Bootstraps built-in Lua scripts (such as syntax definitions and default keymaps) into `ed`.
///
/// # Panics
/// Panics if any bundled script fails to load.
#[must_use]
pub fn bootstrap(mut ed: Editor, lua: &Lua, probe: &RecoveryPolicy) -> Editor {
    for (name, source) in BUNDLED_SCRIPTS {
        let (next_ed, result) = run_source(ed, lua, &format!("={name}"), source, probe);
        if let Err(e) = result {
            panic!("fatal: bundled {name} failed to load: {e}");
        }
        ed = next_ed;
    }
    ed
}

/// A Lua state with sandboxed libraries and the command table and editor API in the registry.
/// The editor API globals are published when an editor is bound for an invocation.
///
/// Only `string`, `table`, `math`, and `utf8` are loaded next to the base functions; unsafe base
/// globals (`dofile`, `loadfile`, `load`, `print`, `warn`, `collectgarbage`) are removed and a memory limit is set
/// so Lua code reaches the file system and processes only through the editor API (I-36).
///
/// # Errors
/// Returns `mlua::Error` if creating the state, setting its memory limit, or installing APIs fails.
pub fn new_state() -> mlua::Result<Lua> {
    let libs = StdLib::STRING | StdLib::TABLE | StdLib::MATH | StdLib::UTF8;
    let lua = Lua::new_with(libs, LuaOptions::default())?;
    lua.set_memory_limit(LUA_MEMORY_LIMIT)?;
    lua.gc_set_mode(mlua::state::GcMode::Generational(Default::default()));
    let g = lua.globals();
    for name in ["dofile", "loadfile", "load", "print", "warn", "collectgarbage"] {
        g.set(name, mlua::Value::Nil)?;
    }
    guard_protected_calls(&lua)?;
    guard_metatables(&lua)?;
    lua.set_named_registry_value(COMMANDS, lua.create_table()?)?;
    let api = lua.create_table()?;
    install_settings_api(&lua, &api)?;
    install_command_api(&lua, &api)?;
    install_syntax_api(&lua, &api)?;
    install_buffer_api(&lua, &api)?;
    install_window_api(&lua, &api)?;
    lua.set_named_registry_value(EDITOR_API, api)?;
    Ok(lua)
}

/// Restore API names and table members without invalidating functions captured by scripts.
fn publish_editor_api(lua: &Lua) -> mlua::Result<()> {
    let globals = lua.globals();
    let api: mlua::Table = lua.named_registry_value(EDITOR_API)?;
    api.for_each(|key: mlua::Value, value: mlua::Value| {
        if let mlua::Value::Table(original) = value {
            let copy = lua.create_table()?;
            original.for_each(|key: mlua::Value, value: mlua::Value| copy.raw_set(key, value))?;
            globals.raw_set(key, copy)
        } else {
            globals.raw_set(key, value)
        }
    })
}

// Lua disables instruction hooks during GC finalizers, including when the VM closes.
fn guard_metatables(lua: &Lua) -> mlua::Result<()> {
    let guarded: mlua::Function = lua
        .load(
            r#"
            local setmetatable, type, rawget, error = setmetatable, type, rawget, error
            return function(value, mt)
                if type(mt) == "table" and rawget(mt, "__gc") ~= nil then
                    error("Lua GC finalizers are disabled", 2)
                end
                return setmetatable(value, mt)
            end
            "#,
        )
        .set_name("=metatable guard")
        .eval()?;
    lua.globals().set("setmetatable", guarded)
}

fn budget_exhausted(lua: &Lua) -> bool {
    lua.app_data_ref::<LuaContext>()
        .is_some_and(|ctx| ctx.hook_ticks.get() > MAX_HOOK_TICKS)
}

// Keep ordinary protected calls, but never let user code resume after a timeout.
// The original functions are captured privately, before user code runs.
fn guard_protected_calls(lua: &Lua) -> mlua::Result<()> {
    let exhausted = lua.create_function(|lua, ()| Ok(budget_exhausted(lua)))?;
    let install: mlua::Function = lua
        .load(
            r#"
            local exhausted = ...
            local pcall, xpcall, error, type = pcall, xpcall, error, type
            local function finish(...)
                if exhausted() then error("Lua instruction limit exceeded", 0) end
                return ...
            end
            return function(...)
                return finish(pcall(...))
            end, function(f, handler, ...)
                if type(handler) ~= "function" then
                    return finish(xpcall(f, handler, ...))
                end
                return finish(xpcall(f, function(err)
                    if exhausted() then return err end
                    return handler(err)
                end, ...))
            end
            "#,
        )
        .set_name("=protected calls")
        .into_function()?;
    let (pcall, xpcall): (mlua::Function, mlua::Function) = install.call(exhausted)?;
    let globals = lua.globals();
    globals.set("pcall", pcall)?;
    globals.set("xpcall", xpcall)
}

pub(super) fn active_context(lua: &Lua) -> mlua::Result<AppDataRef<'_, LuaContext>> {
    lua.app_data_ref::<LuaContext>()
        .ok_or_else(|| mlua::Error::RuntimeError("editor API is not active".to_owned()))
}

/// The editor in `cell`. The cell is full whenever Lua runs (I-15).
fn editor_ref(cell: &RefCell<Option<Editor>>) -> Ref<'_, Editor> {
    Ref::map(cell.borrow(), |opt| {
        opt.as_ref().expect("editor is not in the cell (I-15)")
    })
}

/// Applies an infallible transition `f` to the editor inside `cell`.
fn mutate_editor(cell: &RefCell<Option<Editor>>, f: impl FnOnce(Editor) -> Editor) {
    with_editor_cell(cell, |ed| (f(ed), ()));
}

/// Runs `body` with the editor `cell` and bounded execution hook bound for this invocation.
///
/// # Errors
/// Returns `mlua::Error` if publishing the editor API, installing the hook, or executing `body` fails.
pub(super) fn with_api<R>(
    lua: &Lua,
    cell: Rc<RefCell<Option<Editor>>>,
    probe: RecoveryPolicy,
    body: impl FnOnce(&Lua) -> mlua::Result<R>,
) -> mlua::Result<R> {
    struct ApiGuard<'a>(&'a Lua);
    impl Drop for ApiGuard<'_> {
        fn drop(&mut self) {
            self.0.remove_hook();
            self.0.remove_app_data::<LuaContext>();
        }
    }

    lua.set_app_data(LuaContext {
        cell,
        probe,
        depth: Cell::new(0),
        hook_ticks: Cell::new(0),
    });
    let _guard = ApiGuard(lua);
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(HOOK_STEP_INTERVAL),
        |lua, _| {
            let ctx = active_context(lua)?;
            let next = ctx.hook_ticks.get().saturating_add(1);
            ctx.hook_ticks.set(next);
            if next > MAX_HOOK_TICKS {
                Err(mlua::Error::RuntimeError(
                    "Lua instruction limit exceeded".to_owned(),
                ))
            } else {
                Ok(VmState::Continue)
            }
        },
    )?;
    publish_editor_api(lua)?;
    body(lua)
}
