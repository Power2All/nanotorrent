// Rhai plugins: the engine, its limits, and the adapter that puts the shared
// host API (`api::HostFn`) into it.
//
// Each plugin gets its own engine, holding only the functions it was granted.
// The set of registered functions is what enforces a permission, so sharing an
// engine would share the widest grant with every script.

use std::any::TypeId;
use std::path::Path;

use rhai::{AST, Dynamic, Engine, EvalAltResult, ImmutableString, NativeCallContext, Position, Scope};
use serde_json::Value;

use super::api::{self, HostFn};

/// Ceiling on a single handler call, in Rhai operations. A script that loops
/// forever dies here instead of pinning a core.
pub(super) const MAX_OPERATIONS: u64 = 500_000;

/// Bound the damage a bad script can do.
///
/// Every limit is set explicitly, including the two that only restate Rhai's
/// release defaults. Rhai halves several of them under `debug_assertions`
/// (function expression depth 32 becomes 16, call stack 64 becomes 8), so
/// leaving them alone means a plugin that compiles for a release build failing
/// to parse in a debug one - which is a difference nobody would think to look
/// for and which no test in a debug build could ever catch.
pub(super) fn apply_limits(engine: &mut Engine) {
    engine.set_max_operations(MAX_OPERATIONS);
    // A host the watchdog gave up on stops here, not at the budget.
    engine.on_progress(|_| super::abandoned().then_some(Dynamic::UNIT));
    engine.set_max_call_levels(64);
    engine.set_max_expr_depths(64, 32);

    // Twice what one HTTP response may be, NOT an independent number. A
    // plugin holds a fetched body in a string and then builds something out of
    // it, so the ceiling has to leave room for both. It was 64 KB against a
    // 4 MB fetch limit, which meant any feed larger than 64 KB died with
    // "Length of string too large" - a limit the plugin author cannot see,
    // cannot raise, and did nothing to deserve.
    engine.set_max_string_size(2 * api::HTTP_LIMIT);

    // Items in one feed, elements in one JSON array. Deliberately not tied to
    // the byte limits: this bounds how much a script can build, and a feed
    // with ten thousand entries is pathological rather than large.
    engine.set_max_array_size(50_000);
    engine.set_max_map_size(50_000);
}

/// How deep a value handed to the host may nest - `parse_json`'s limit too.
const DEPTH_MAX: usize = 128;

/// A script value as the shared API reads it.
///
/// Rhai bounds an array's length but not how deep arrays nest, and
/// converting one is a recursion per level: `a = [a]` ten thousand times,
/// handed to `log`, overflowed the plugin thread's stack and took the whole
/// client down with it. Refused here instead, with the depth walked under a
/// ceiling so the walk cannot overflow either.
pub(super) fn to_value(d: &Dynamic) -> Result<Value, Box<EvalAltResult>> {
    fn shallow(d: &Dynamic, left: usize) -> bool {
        if let Some(a) = d.read_lock::<rhai::Array>() {
            return left > 0 && a.iter().all(|x| shallow(x, left - 1));
        }
        if let Some(m) = d.read_lock::<rhai::Map>() {
            return left > 0 && m.values().all(|x| shallow(x, left - 1));
        }
        true
    }
    if !shallow(d, DEPTH_MAX) {
        return Err(format!("a value nested more than {DEPTH_MAX} deep").into());
    }
    rhai::serde::from_dynamic(d)
}

/// Register one host function, once for each number of arguments it takes.
///
/// Every parameter is `Dynamic`, which Rhai matches against any type, so the
/// function sees whatever the script passed and `api::Args` decides whether
/// it will do - with an error that names the function and the argument, in
/// place of the "function not found" a typed signature used to give.
pub(super) fn register_fn(engine: &mut Engine, f: &HostFn) {
    let body = |call: api::HostCall| {
        move |_: NativeCallContext, args: &mut [&mut Dynamic]| -> Result<Dynamic, Box<EvalAltResult>> {
            let values = args.iter().map(|a| to_value(a)).collect::<Result<Vec<_>, _>>()?;
            let answer = call(&values).map_err(|message| -> Box<EvalAltResult> {
                EvalAltResult::ErrorRuntime(message.into(), Position::NONE).into()
            })?;
            rhai::serde::to_dynamic(&answer)
        }
    };
    // Rhai ships a `parse_json(string)` of its own, which throws on broken
    // JSON where ours answers `()`. A built-in whose types match exactly is
    // chosen over a `Dynamic` one, so ours is registered with that exact
    // signature too, which puts it first.
    if f.name == "parse_json" {
        engine.register_raw_fn(f.name, [TypeId::of::<ImmutableString>()], body(f.call.clone()));
    }
    for arity in f.arities.clone() {
        engine.register_raw_fn(f.name, vec![TypeId::of::<Dynamic>(); arity], body(f.call.clone()));
    }
}

/// One loaded Rhai plugin.
pub(super) struct RhaiScript {
    engine: Engine,
    ast: AST,
    /// Per-plugin state, so a script can keep values between events without
    /// globals shared with other plugins.
    scope: Scope<'static>,
}

impl RhaiScript {
    /// Compile the script with these host functions and run its top level
    /// once, so it can set up state.
    pub(super) fn load(path: &Path, fns: &[HostFn]) -> Result<Self, String> {
        let mut engine = Engine::new();
        apply_limits(&mut engine);
        // `import` reaches the shared lib/ folder beside the plugins, and
        // only that - Rhai's own default would load a file from anywhere.
        engine.set_module_resolver(super::libs::LibResolver::new(super::libs::dir(
            path.parent().unwrap_or(Path::new(".")),
        )));
        for f in fns {
            register_fn(&mut engine, f);
        }
        let ast = engine.compile_file(path.to_path_buf()).map_err(|e| e.to_string())?;
        // Top-level statements run once here. Anything a handler needs later
        // has to live in this scope.
        let mut scope = Scope::new();
        engine
            .run_ast_with_scope(&mut scope, &ast)
            .map_err(|e| format!("failed on load: {e}"))?;
        Ok(RhaiScript { engine, ast, scope })
    }

    /// Compile only, for Preferences: whether the file parses, without
    /// running a line of it. Rhai resolves function names at call time, so a
    /// bare engine is enough to check syntax.
    pub(super) fn check(path: &Path) -> Option<String> {
        Engine::new().compile_file(path.to_path_buf()).err().map(|e| e.to_string())
    }

    /// True when the script defines a handler with this name and arity.
    /// Arity is part of the match: a handler taking the wrong number of
    /// arguments is a mistake to report, not a call to make.
    pub(super) fn handles(&self, func: &str, params: usize) -> bool {
        self.ast.iter_functions().any(|f| f.name == func && f.params.len() == params)
    }

    /// Call a handler. The caller has checked `handles`.
    pub(super) fn call(&mut self, func: &str, args: &[Value]) -> Result<(), String> {
        self.invoke(func, args).map(|_| ())
    }

    fn invoke(&mut self, func: &str, args: &[Value]) -> Result<Dynamic, String> {
        let args = args
            .iter()
            .map(rhai::serde::to_dynamic)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        self.engine
            .call_fn::<Dynamic>(&mut self.scope, &self.ast, func, args)
            .map_err(|e| e.to_string())
    }

    /// Call a function and hand back what it returned: the hooks whose answer
    /// matters (`on_torrent_adding`), and the tests that read results back.
    pub(super) fn eval(&mut self, func: &str, args: &[Value]) -> Result<Value, String> {
        to_value(&self.invoke(func, args)?).map_err(|e| e.to_string())
    }

    /// Compiled from source and not run, for the tests that only ask which
    /// handlers a script defines.
    #[cfg(test)]
    pub(super) fn compile_only(source: &str) -> Result<Self, String> {
        let engine = Engine::new();
        let ast = engine.compile(source).map_err(|e| e.to_string())?;
        Ok(RhaiScript { engine, ast, scope: Scope::new() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A value nested past the limit is refused on its way to the host,
    /// instead of overflowing the stack converting it; one within it is not.
    #[test]
    fn a_deeply_nested_value_is_refused_not_a_crash() {
        let dir = std::env::temp_dir().join(format!("nanotorrent-rhai-deep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("deep.rhai");
        std::fs::write(&path, "fn nest(n) { let a = []; for i in 0..n { a = [a]; } a }").unwrap();
        // On a stack the size the plugin thread gets: building the value and
        // dropping it recurse too, which is what that size is for.
        let run = move || {
            let mut s = RhaiScript::load(&path, &[]).unwrap();
            let err = s.eval("nest", &[serde_json::json!(10_000)]).unwrap_err();
            assert!(err.contains("nested more than"), "{err}");
            assert!(s.eval("nest", &[serde_json::json!(100)]).is_ok());
        };
        std::thread::Builder::new().stack_size(256 << 20).spawn(run).unwrap().join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
