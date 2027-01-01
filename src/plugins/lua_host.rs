// Lua plugins: a sandboxed Lua 5.4 state per plugin, carrying the same host
// API as a Rhai plugin.
//
// Rhai takes its limits as constructor arguments; Lua's are built here by
// hand, and each one is a wall a test in `tests` below leans on:
//
// - Only the libraries with no way out: table, string, utf8, math, coroutine.
//   No io, no os, no package, no debug. `require` is NanoTorrent's own: a
//   bare name, read from the plugins' lib/ folder and nowhere else.
// - Of the base library, the loaders are removed - `load` would accept a
//   binary chunk, which is a way out of the VM - and `collectgarbage` with
//   them. `print` writes to the log, as Rhai's does.
// - A memory ceiling, enforced by the allocator, so a table that grows forever
//   fails with "not enough memory" instead of taking the client with it.
// - An instruction budget per call, counted by a hook. A script that loops
//   forever is stopped - and stays stopped: `pcall`, `xpcall` and
//   `coroutine.resume` are wrapped so a caught "ran too long" is thrown again,
//   which is what stops `while true do pcall(spin) end` from living for ever.
//
// One state per plugin, as one engine per Rhai plugin, so a function a plugin
// was not granted is a nil global in its state and nowhere else.

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;

use mlua::serde::{DeserializeOptions, SerializeOptions};
use mlua::{HookTriggers, Lua, LuaOptions, LuaSerdeExt, MultiValue, StdLib, VmState, chunk::ChunkMode};
use serde_json::Value;

use super::api::HostFn;

/// Bytes one plugin's Lua state may hold. Twice the largest HTTP body plus
/// room to parse it is a few megabytes; sixty-four leaves a generous margin
/// without letting one plugin hold the machine.
pub(super) const MEMORY_LIMIT: usize = 64 * 1024 * 1024;

/// The hook fires every this many VM instructions...
const HOOK_EVERY: u32 = 1_000;

/// ...and a single call may run this many hook periods: ten million
/// instructions, a fraction of a second on anything that runs NanoTorrent.
/// Lua instructions are smaller than Rhai operations, so this is in the same
/// spirit as Rhai's `MAX_OPERATIONS` rather than the same number.
const BUDGET: u32 = 10_000;

/// What a plugin that ran out of budget is told.
const TOO_LONG: &str = "the plugin ran too long and was stopped";

/// The standard libraries a plugin gets. See the note at the top.
fn libraries() -> StdLib {
    StdLib::TABLE | StdLib::STRING | StdLib::UTF8 | StdLib::MATH | StdLib::COROUTINE
}

/// What comes back from Lua, as the shared API reads it.
///
/// Unsupported types - a function, a coroutine - become null rather than an
/// error: a script passing a table that happens to hold a callback should get
/// its data through, not a refusal about the callback.
fn to_value(lua: &Lua, v: mlua::Value) -> mlua::Result<Value> {
    lua.from_value_with(v, DeserializeOptions::new().deny_unsupported_types(false))
}

/// What the shared API answered, as a Lua value. Null is `nil`, not mlua's
/// `null` sentinel: a Lua author tests `if x == nil`, and a missing field in a
/// table should look missing.
fn to_lua(lua: &Lua, v: &Value) -> mlua::Result<mlua::Value> {
    lua.to_value_with(
        v,
        SerializeOptions::new()
            .serialize_none_to_null(false)
            .serialize_unit_to_null(false),
    )
}

/// One host function as a Lua global.
///
/// Lua calls with however many arguments it likes; missing ones are `nil`,
/// which is how a Lua author expects `remove(hash)` to mean `remove(hash,
/// nil)`. So the arguments are padded with null up to the fewest the function
/// takes, trailing nils past that are dropped, and only too MANY is an error.
fn host_function(lua: &Lua, f: &HostFn) -> mlua::Result<mlua::Function> {
    let (name, min, max, call) = (f.name, *f.arities.start(), *f.arities.end(), f.call.clone());
    lua.create_function(move |lua, args: MultiValue| {
        let mut values = args
            .into_iter()
            .map(|v| to_value(lua, v))
            .collect::<mlua::Result<Vec<_>>>()?;
        while values.len() > min && values.last() == Some(&Value::Null) {
            values.pop();
        }
        if values.len() > max {
            return Err(mlua::Error::runtime(format!(
                "{name} takes at most {max} argument(s), {} were given",
                values.len()
            )));
        }
        values.resize(values.len().max(min), Value::Null);
        let answer = call(&values).map_err(mlua::Error::runtime)?;
        to_lua(lua, &answer)
    })
}

/// The wrappers that keep a stopped script stopped. Lua, because they have to
/// stay yieldable - a native `pcall` around a coroutine body must still let it
/// yield, and a Rust wrapper would not.
///
/// `stopped` is the one function they are handed, as a chunk argument: it is
/// an upvalue of these closures and a global nowhere, so a script cannot
/// replace it.
const GUARDS: &str = r#"
local stopped, message, limit = ...
local pack, unpack, raw_error = table.pack, table.unpack, error
local function rethrow(r)
    if stopped() then raw_error(message, 0) end
    return unpack(r, 1, r.n)
end
local raw_pcall, raw_xpcall, raw_resume = pcall, xpcall, coroutine.resume
pcall = function(...) return rethrow(pack(raw_pcall(...))) end
xpcall = function(...) return rethrow(pack(raw_xpcall(...))) end
coroutine.resume = function(...) return rethrow(pack(raw_resume(...))) end

-- The budget is counted per VM instruction, so it cannot see inside one C
-- call, and Lua turns hooks off while a finalizer runs. These are the ways
-- into either that would run for ever: a __gc (also run at close, so a
-- reload would hang too), and two C loops whose length the script picks.
local raw_setmetatable, rawget, type, tonumber, max = setmetatable, rawget, type, tonumber, math.max
setmetatable = function(t, mt)
    if type(mt) == "table" and rawget(mt, "__gc") ~= nil then
        raw_error("__gc is not available to plugins", 2)
    end
    return raw_setmetatable(t, mt)
end
local raw_rep = string.rep
string.rep = function(s, n, sep)
    local count, width = tonumber(n) or 0, #tostring(s) + (sep ~= nil and #tostring(sep) or 0)
    if count * max(width, 1) > limit then raw_error("string.rep: the result would be too large", 2) end
    return raw_rep(s, n, sep)
end
local raw_move = table.move
table.move = function(a1, f, e, ...)
    if (tonumber(e) or 0) - (tonumber(f) or 0) > 10000000 then raw_error("table.move: the range is too large", 2) end
    return raw_move(a1, f, e, ...)
end
-- These loop in C up to the table's length, which a __len metamethod can
-- make anything: #t here asks that metamethod in Lua, where the budget
-- still counts, and refuses a length no real table has.
local function sized(name, raw, last)
    return function(t, ...)
        local n = last(t, ...)
        if (tonumber(n) or 0) > 10000000 then raw_error("table." .. name .. ": the table is too long", 2) end
        return raw(t, ...)
    end
end
local function len(t) return #t end
table.insert = sized("insert", table.insert, len)
table.remove = sized("remove", table.remove, len)
table.sort = sized("sort", table.sort, len)
table.concat = sized("concat", table.concat, function(t, sep, i, j)
    return (tonumber(j) or #t) - (tonumber(i) or 1)
end)
"#;

/// One loaded Lua plugin.
pub(super) struct LuaScript {
    lua: Lua,
    /// Hook periods used by the call in progress. Reset at the start of each.
    used: Rc<Cell<u32>>,
}

impl LuaScript {
    /// A sandboxed state with these host functions, and the script's top
    /// level run once, so it can set up state.
    pub(super) fn load(path: &Path, source: &str, fns: &[HostFn]) -> Result<Self, String> {
        let script = Self::sandbox(fns).map_err(|e| e.to_string())?;
        let lib = super::libs::dir(path.parent().unwrap_or(Path::new(".")));
        install_require(&script.lua, lib).map_err(|e| e.to_string())?;
        script.used.set(0);
        script
            .lua
            .load(source)
            .set_name(chunk_name(path))
            .set_mode(ChunkMode::Text)
            .exec()
            .map_err(|e| format!("failed on load: {e}"))?;
        Ok(script)
    }

    fn sandbox(fns: &[HostFn]) -> mlua::Result<Self> {
        let lua = Lua::new_with(libraries(), LuaOptions::default())?;
        lua.set_memory_limit(MEMORY_LIMIT)?;

        let globals = lua.globals();
        for name in ["dofile", "loadfile", "load", "collectgarbage"] {
            globals.raw_set(name, mlua::Nil)?;
        }
        // Bytecode out is as much a hole as bytecode in.
        globals.get::<mlua::Table>("string")?.raw_set("dump", mlua::Nil)?;
        // `print` is where a Lua author's first debug line goes. The log is
        // where a Rhai plugin's goes; this keeps the two in the same place.
        globals.raw_set(
            "print",
            lua.create_function(|lua, args: MultiValue| {
                let words: Vec<String> = args
                    .iter()
                    .map(|v| lua.coerce_string(v.clone()).ok().flatten().map_or_else(
                        // As Lua's own `print` writes it: `nil`, `true`,
                        // `table: 0x...` - not the Rust value's Debug form.
                        || v.to_string().unwrap_or_else(|_| format!("{v:?}")),
                        |s| s.to_string_lossy(),
                    ))
                    .collect();
                crate::plugins::api::plugin_log(&words.join("\t"));
                Ok(())
            })?,
        )?;

        let used = Rc::new(Cell::new(0u32));
        let stopped = {
            let used = used.clone();
            lua.create_function(move |_, ()| Ok(used.get() > BUDGET || super::abandoned()))?
        };
        lua.load(GUARDS).set_name("=guards").call::<()>((stopped, TOO_LONG, MEMORY_LIMIT))?;

        for f in fns {
            globals.raw_set(f.name, host_function(&lua, f)?)?;
        }

        // Installed last, so building the sandbox does not spend a script's
        // budget. Every hook period past the budget throws again, so a script
        // that catches the first one does not get to carry on.
        let counter = used.clone();
        lua.set_global_hook(HookTriggers::new().every_nth_instruction(HOOK_EVERY), move |_, _| {
            let n = counter.get().saturating_add(1);
            counter.set(n);
            if n > BUDGET || super::abandoned() {
                Err(mlua::Error::runtime(TOO_LONG))
            } else {
                Ok(VmState::Continue)
            }
        })?;

        Ok(LuaScript { lua, used })
    }

    /// Compile only, for Preferences: whether the file parses, without
    /// running a line of it.
    pub(super) fn check(path: &Path, source: &str) -> Option<String> {
        let lua = Lua::new_with(StdLib::NONE, LuaOptions::default()).ok()?;
        lua.load(source)
            .set_name(chunk_name(path))
            .set_mode(ChunkMode::Text)
            .into_function()
            .err()
            .map(|e| e.to_string())
    }

    /// True when the script has a global function by this name. Lua has no
    /// declared arity - a handler may ignore what it is handed - so the name is
    /// the whole match.
    pub(super) fn handles(&self, func: &str) -> bool {
        matches!(self.lua.globals().raw_get::<mlua::Value>(func), Ok(mlua::Value::Function(_)))
    }

    /// Call a handler. The caller has checked `handles`.
    pub(super) fn call(&mut self, func: &str, args: &[Value]) -> Result<(), String> {
        self.eval(func, args).map(|_| ())
    }

    /// Call a function and hand back what it returned: the hooks whose answer
    /// matters (`on_torrent_adding`), and the tests that read results back.
    pub(super) fn eval(&mut self, func: &str, args: &[Value]) -> Result<Value, String> {
        let f: mlua::Function = self.lua.globals().get(func).map_err(|e| e.to_string())?;
        let args = args
            .iter()
            .map(|v| to_lua(&self.lua, v))
            .collect::<mlua::Result<MultiValue>>()
            .map_err(|e| e.to_string())?;
        self.used.set(0);
        let out: mlua::Value = f.call(args).map_err(|e| e.to_string())?;
        to_value(&self.lua, out).map_err(|e| e.to_string())
    }
}

/// `require(name)`: a library from `lib`, run once per plugin and its result
/// kept, as Lua's own does. A library that returns nothing is `true`, also as
/// Lua's does.
fn install_require(lua: &Lua, lib: std::path::PathBuf) -> mlua::Result<()> {
    let loaded = lua.create_table()?;
    let require = lua.create_function(move |lua, name: String| {
        let have: mlua::Value = loaded.raw_get(name.as_str())?;
        if !have.is_nil() {
            return Ok(have);
        }
        let path = super::libs::find(&lib, &name, "lua").map_err(mlua::Error::runtime)?;
        let source = std::fs::read_to_string(&path).map_err(|e| mlua::Error::runtime(e.to_string()))?;
        // Marked before it runs, so two libraries requiring each other get
        // `true` back instead of recursing until the stack gives out.
        loaded.raw_set(name.as_str(), true)?;
        let value: mlua::Value = lua
            .load(source)
            .set_name(format!("@lib/{name}.lua"))
            .set_mode(ChunkMode::Text)
            .call(())?;
        let value = if value.is_nil() { mlua::Value::Boolean(true) } else { value };
        loaded.raw_set(name.as_str(), value.clone())?;
        Ok(value)
    })?;
    lua.globals().raw_set("require", require)
}

/// How a script is named in its own error messages: `@file.lua`, so a
/// traceback says `file.lua:12:` rather than quoting the first line of source.
fn chunk_name(path: &Path) -> String {
    format!(
        "@{}",
        path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn script(source: &str) -> LuaScript {
        script_with(source, Vec::new())
    }

    fn script_with(source: &str, fns: Vec<HostFn>) -> LuaScript {
        LuaScript::load(Path::new("test.lua"), source, &fns).unwrap_or_else(|e| panic!("{e}"))
    }

    /// The libraries and loaders a plugin must not have. Each of these is a
    /// way out of the sandbox - to the filesystem, to other processes, to
    /// arbitrary bytecode - so each is asserted absent, by name.
    #[test]
    fn the_sandbox_has_no_way_out() {
        let mut s = script("");
        for name in [
            "io", "os", "package", "debug", "dofile", "loadfile", "load", "loadstring",
            "collectgarbage",
        ] {
            let code = format!("function probe() return {name} == nil end");
            s.lua.load(code).exec().unwrap();
            assert_eq!(s.eval("probe", &[]).unwrap(), json!(true), "{name} must not exist");
        }
        s.lua.load("function probe() return string.dump == nil end").exec().unwrap();
        assert_eq!(s.eval("probe", &[]).unwrap(), json!(true), "string.dump must not exist");

        // What a plugin does get still works.
        s.lua
            .load(
                "function probe() return string.upper('a') .. math.floor(2.5) .. utf8.char(0x41) \
                 .. table.concat({1, 2}, ',') .. type(coroutine.create(print)) end",
            )
            .exec()
            .unwrap();
        assert_eq!(s.eval("probe", &[]).unwrap(), json!("A2A1,2thread"));
    }

    /// `require` reads a bare name from lib/ beside the plugin, once, and
    /// nothing outside it.
    #[test]
    fn require_reaches_lib_and_nothing_else() {
        let root = crate::bittorrent::ScratchDir::new("lua-lib");
        let lib = crate::plugins::libs::dir(&root);
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join("util.lua"), "count = (count or 0) + 1 return { twice = function(x) return x * 2 end }").unwrap();
        std::fs::write(root.join("outside.lua"), "return 1").unwrap();
        let mut s = LuaScript::load(
            &root.join("p.lua"),
            "function probe() local u = require('util') local again = require('util')              return u.twice(21) .. ',' .. count .. ',' .. tostring(u == again) end              function escape(name) local ok, err = pcall(require, name) return tostring(ok) .. ':' .. tostring(err) end",
            &[],
        )
        .unwrap();
        assert_eq!(s.eval("probe", &[]).unwrap(), json!("42,1,true"));
        for name in ["../outside", "/etc/passwd", "missing", "a.b"] {
            let out = s.eval("escape", &[json!(name)]).unwrap();
            let out = out.as_str().unwrap();
            assert!(out.starts_with("false:"), "{name}: {out}");
        }
    }

    /// A binary chunk is refused even if a script found a way to hand one in:
    /// the loader is told text only.
    #[test]
    fn bytecode_is_refused() {
        let err = LuaScript::load(Path::new("bin.lua"), "\x1bLua", &[]).err().unwrap();
        assert!(err.contains("binary") || err.contains("attempt to load"), "{err}");
    }

    /// A loop that never ends is stopped, with a message that says why.
    #[test]
    fn an_endless_loop_is_stopped() {
        let mut s = script("function spin() while true do end end");
        let err = s.call("spin", &[]).unwrap_err();
        assert!(err.contains(TOO_LONG), "{err}");

        // And the next call gets a fresh budget rather than inheriting the
        // exhausted one.
        s.lua.load("function quick() return 1 end").exec().unwrap();
        assert_eq!(s.eval("quick", &[]).unwrap(), json!(1));
    }

    /// The top level is held to the same budget as a handler.
    #[test]
    fn an_endless_loop_at_load_is_stopped() {
        let err = LuaScript::load(Path::new("t.lua"), "while true do end", &[]).err().unwrap();
        assert!(err.contains(TOO_LONG), "{err}");
    }

    /// Catching the error is not a way to keep running.
    #[test]
    fn pcall_does_not_outlive_the_budget() {
        for body in [
            "while true do pcall(function() while true do end end) end",
            "while true do xpcall(function() while true do end end, function(e) return e end) end",
            "while true do coroutine.resume(coroutine.create(function() while true do end end)) end",
            // A loop inside a coroutine, which the hook has to reach too.
            "local co = coroutine.wrap(function() while true do end end) co()",
        ] {
            let mut s = script(&format!("function spin() {body} end"));
            let err = s.call("spin", &[]).unwrap_err();
            assert!(err.contains(TOO_LONG), "{body}: {err}");
        }
    }

    /// What runs inside one C call, or in a finalizer, is out of the hook's
    /// sight: each way in is refused before it starts, and the ordinary use of
    /// the same functions still works.
    #[test]
    fn nothing_runs_where_the_budget_cannot_see() {
        for body in [
            "setmetatable({}, { __gc = function() while true do end end })",
            "string.rep('', math.maxinteger)",
            "('x'):rep(1e12)",
            "string.rep('a', 1e9, ',')",
            "table.move({}, 1, math.maxinteger, 1)",
            // A length that is a lie, which these four loop up to in C.
            "table.insert(setmetatable({}, { __len = function() return math.maxinteger - 1 end }), 1, 0)",
            "table.remove(setmetatable({}, { __len = function() return math.maxinteger - 1 end }), 1)",
            "table.sort(setmetatable({}, { __len = function() return math.maxinteger - 1 end }))",
            "table.concat(setmetatable({}, { __index = function() return 'x' end }), '', 1, math.maxinteger)",
        ] {
            let mut s = script(&format!("function f() {body} end"));
            let err = s.call("f", &[]).unwrap_err();
            assert!(!err.contains(TOO_LONG), "{body}: should be refused at once, not run out: {err}");
        }
        let mut s = script(
            "function f()
                 local t = setmetatable({}, { __index = function() return 1 end })
                 local l = {3, 1}
                 table.insert(l, 2) table.insert(l, 1, 4) table.sort(l) table.remove(l, 1)
                 return t.x .. string.rep('ab', 3, '-') .. ('z'):rep(2) .. table.concat(table.move({1, 2}, 1, 2, 2), '')
                     .. table.concat(l, ',')
             end",
        );
        assert_eq!(s.eval("f", &[]).unwrap(), json!("1ab-ab-abzz1122,3,4"));
    }

    /// An ordinary pcall still behaves like one.
    #[test]
    fn pcall_still_catches_ordinary_errors() {
        let mut s = script(
            "function f()
                 local ok, err = pcall(error, 'boom', 0)
                 local co = coroutine.create(function(a) local b = coroutine.yield(a + 1) return b * 2 end)
                 local _, first = coroutine.resume(co, 1)
                 local _, second = coroutine.resume(co, 10)
                 return { ok = ok, err = err, first = first, second = second }
             end",
        );
        assert_eq!(
            s.eval("f", &[]).unwrap(),
            json!({ "ok": false, "err": "boom", "first": 2, "second": 20 })
        );
    }

    /// A table that grows forever hits the ceiling, and the state is still
    /// usable afterwards.
    #[test]
    fn memory_is_bounded() {
        let mut s = script(
            "function hog() local t = {} for i = 1, 1e9 do t[i] = string.rep('x', 1024) .. i end end
             function small() return 'fine' end",
        );
        let err = s.call("hog", &[]).unwrap_err();
        assert!(err.contains("memory") || err.contains(TOO_LONG), "{err}");
        assert_eq!(s.eval("small", &[]).unwrap(), json!("fine"));
    }

    /// Values cross in both directions without changing shape: nil is
    /// missing, integers stay integers, lists stay lists.
    #[test]
    fn values_cross_intact() {
        let echo = HostFn::new("echo", 0..=3, |a| Ok(Value::Array((0..a.len()).map(|i| a.get(i).clone()).collect())));
        let mut s = script_with(
            "function f()
                 local r = echo({ 1, 2.5, 'x' }, { a = true, b = { c = 3 } }, 7)
                 return { n = #r, list = r[1], map = r[2], int = math.type(r[3]) }
             end
             function g(t) return t.missing == nil and t.list[2] == 'b' and math.type(t.n) end",
            vec![echo],
        );
        assert_eq!(
            s.eval("f", &[]).unwrap(),
            json!({ "n": 3, "list": [1, 2.5, "x"], "map": { "a": true, "b": { "c": 3 } }, "int": "integer" })
        );
        assert_eq!(
            s.eval("g", &[json!({ "missing": null, "list": ["a", "b"], "n": 4 })]).unwrap(),
            json!("integer")
        );
    }

    /// Lua's own argument conventions: a missing trailing argument is nil, a
    /// trailing nil is not an argument, and too many is an error naming the
    /// function.
    #[test]
    fn arguments_follow_lua_conventions() {
        let count = HostFn::new("count", 1..=2, |a| Ok(json!(a.len())));
        let mut s = script_with(
            "function a() return count() end
             function b() return count('x', nil) end
             function c() return count('x', 'y') end
             function d() return count('x', 'y', 'z') end",
            vec![count],
        );
        assert_eq!(s.eval("a", &[]).unwrap(), json!(1), "padded to the fewest it takes");
        assert_eq!(s.eval("b", &[]).unwrap(), json!(1), "a trailing nil is dropped");
        assert_eq!(s.eval("c", &[]).unwrap(), json!(2));
        let err = s.eval("d", &[]).unwrap_err();
        assert!(err.contains("count takes at most 2"), "{err}");
    }

    /// A host function's own refusal arrives as a Lua error that pcall can
    /// see - with the function and argument named.
    #[test]
    fn a_wrong_argument_is_a_catchable_error() {
        let want_string = HostFn::new("want_string", 1..=1, |a| a.str(0).map(|s| json!(s)));
        let mut s = script_with(
            "function f() local ok, err = pcall(want_string, 5) return { ok = ok, err = tostring(err) } end",
            vec![want_string],
        );
        let out = s.eval("f", &[]).unwrap();
        assert_eq!(out["ok"], json!(false));
        assert!(
            out["err"].as_str().unwrap().contains("want_string: argument 1 must be a string"),
            "{out}"
        );
    }

    /// A Lua handler is any global function, whatever its arity - and a global
    /// that is not a function is not a handler.
    #[test]
    fn handlers_are_global_functions() {
        let s = script("function on_tick() end\non_error = 5\nlocal function on_hidden() end");
        assert!(s.handles("on_tick"));
        assert!(!s.handles("on_error"), "a number is not a handler");
        assert!(!s.handles("on_hidden"), "a local is not a handler");
        assert!(!s.handles("on_nothing"));
    }

    /// A syntax error is found without running anything.
    #[test]
    fn check_reports_syntax_without_running() {
        assert!(LuaScript::check(Path::new("x.lua"), "function f( end").is_some());
        // Compiles, and would loop forever if it ran - check must not run it.
        assert!(LuaScript::check(Path::new("x.lua"), "while true do end").is_none());
    }

    /// `print` is where a Lua author's first debug line goes: to the log,
    /// tagged `plugin` as `log()` is, each argument written out and separated
    /// by tabs as Lua's own `print` would - including the ones that are not
    /// text.
    #[test]
    fn print_goes_to_the_log() {
        #[derive(Clone, Default)]
        struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Captured {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt().with_writer(move || writer.clone()).with_ansi(false).finish();
        tracing::subscriber::with_default(subscriber, || {
            script("function say() print('hello', 42, nil, true) end").call("say", &[]).unwrap();
        });
        let out = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        let line = out.lines().find(|l| l.contains("hello")).unwrap_or_else(|| panic!("nothing logged: {out:?}"));
        assert!(line.contains("plugin:"), "{line}");
        assert!(line.ends_with("hello\t42\tnil\ttrue"), "as Lua writes them: {line:?}");
    }

    /// A library is held to the size of a plugin: one past it is refused
    /// by name, not loaded.
    #[test]
    fn an_oversized_library_is_refused() {
        let root = crate::bittorrent::ScratchDir::new("lua-biglib");
        let lib = crate::plugins::libs::dir(&root);
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join("huge.lua"), vec![b' '; crate::plugins::install::MAX_BYTES + 1]).unwrap();
        let mut s = LuaScript::load(
            &root.join("p.lua"),
            "function load_it() local ok, err = pcall(require, 'huge') return tostring(ok) .. ':' .. tostring(err) end",
            &[],
        )
        .unwrap();
        let out = s.eval("load_it", &[]).unwrap();
        let out = out.as_str().unwrap();
        assert!(out.starts_with("false:") && out.contains("library huge is larger than"), "{out}");
    }
}
