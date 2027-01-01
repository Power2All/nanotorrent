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

/// What one Rhai plugin may hold: what a Lua one may. Signed, as the count is.
pub(super) const MEMORY_LIMIT: isize = super::lua_host::MEMORY_LIMIT as isize;

/// Rhai has no allocator hook, and its per-value limits miss what closures
/// and curried functions capture: a script could grow without bound. So the
/// process allocator counts, on the plugin thread, while a Rhai plugin's own
/// code runs - per plugin, carried from call to call, so what a handler keeps
/// in its scope stays on its bill. Host functions run uncounted: what they
/// build is the host's.
///
/// ponytail: approximate - memory a plugin's call allocates and something
/// else frees later (an error message the host logs) stays on its bill. The
/// ceiling is far above what any real plugin holds, so the drift does not
/// reach it.
mod meter {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        /// Bytes held by the plugin whose code is running on this thread;
        /// None while none is. Const and drop-free, so the allocator can
        /// read it without allocating.
        static HELD: Cell<Option<isize>> = const { Cell::new(None) };
    }

    fn add(n: isize) {
        let _ = HELD.try_with(|h| {
            if let Some(v) = h.get() {
                h.set(Some(v + n));
            }
        });
    }

    struct Counting;

    // SAFETY: every call is passed straight to `System`; the counting only
    // touches a thread-local Cell.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            let p = unsafe { System.alloc(l) };
            if !p.is_null() {
                add(l.size() as isize);
            }
            p
        }
        unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
            let p = unsafe { System.alloc_zeroed(l) };
            if !p.is_null() {
                add(l.size() as isize);
            }
            p
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            unsafe { System.dealloc(p, l) };
            add(-(l.size() as isize));
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
            let q = unsafe { System.realloc(p, l, new) };
            if !q.is_null() {
                add(new as isize - l.size() as isize);
            }
            q
        }
    }

    #[global_allocator]
    static GLOBAL: Counting = Counting;

    /// Run `f` with this thread's allocations counted onto `held`.
    pub(super) fn counted<T>(held: &mut isize, f: impl FnOnce() -> T) -> T {
        let outer = HELD.replace(Some(*held));
        let out = f();
        *held = HELD.replace(outer).unwrap_or(*held);
        out
    }

    /// Run `f` without counting - host work inside a plugin's call.
    pub(super) fn uncounted<T>(f: impl FnOnce() -> T) -> T {
        let outer = HELD.replace(None);
        let out = f();
        HELD.set(outer);
        out
    }

    /// Is the plugin running on this thread over its ceiling?
    pub(super) fn over() -> bool {
        HELD.get().is_some_and(|v| v > super::MEMORY_LIMIT)
    }
}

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
    engine.on_progress(|_| {
        if meter::over() {
            return Some(Dynamic::from(format!("the plugin holds more than {} MB", MEMORY_LIMIT >> 20)));
        }
        super::abandoned().then_some(Dynamic::UNIT)
    });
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
            // The host's work is the host's; what it hands back to the script
            // is the script's, so that copy is made counted.
            let answer = meter::uncounted(|| call(&values));
            let out = match &answer {
                Ok(v) => rhai::serde::to_dynamic(v),
                Err(m) => Err(EvalAltResult::ErrorRuntime(m.as_str().into(), Position::NONE).into()),
            };
            meter::uncounted(|| drop(answer));
            out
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
    /// Bytes this plugin's code holds; see [`meter`].
    held: isize,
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
        let mut held = 0;
        meter::counted(&mut held, || engine.run_ast_with_scope(&mut scope, &ast).map_err(|e| describe(&e)))
            .map_err(|e| format!("failed on load: {e}"))?;
        Ok(RhaiScript { engine, ast, scope, held })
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
        self.invoke(func, args, false).map(|_| ())
    }

    /// Call `func`, counted (see [`meter`]); with `answer`, what it returned
    /// as JSON, which is built uncounted - it is the host's to keep.
    fn invoke(&mut self, func: &str, args: &[Value], answer: bool) -> Result<Value, String> {
        let (engine, ast, scope) = (&self.engine, &self.ast, &mut self.scope);
        meter::counted(&mut self.held, || {
            let args = args.iter().map(rhai::serde::to_dynamic).collect::<Result<Vec<_>, _>>();
            let result = args.and_then(|args| engine.call_fn::<Dynamic>(scope, ast, func, args));
            meter::uncounted(|| match &result {
                Ok(d) if answer => to_value(d).map_err(|e| e.to_string()),
                Ok(_) => Ok(Value::Null),
                Err(e) => Err(describe(e)),
            })
        })
    }

    /// Call a function and hand back what it returned: the hooks whose answer
    /// matters (`on_torrent_adding`), and the tests that read results back.
    pub(super) fn eval(&mut self, func: &str, args: &[Value]) -> Result<Value, String> {
        self.invoke(func, args, true)
    }

    /// Compiled from source and not run, for the tests that only ask which
    /// handlers a script defines.
    #[cfg(test)]
    pub(super) fn compile_only(source: &str) -> Result<Self, String> {
        let engine = Engine::new();
        let ast = engine.compile(source).map_err(|e| e.to_string())?;
        Ok(RhaiScript { engine, ast, scope: Scope::new(), held: 0 })
    }
}

/// An error as the plugin window shows it: a call the memory ceiling stopped
/// says so, where Rhai's own text is a bare "Script terminated".
fn describe(e: &EvalAltResult) -> String {
    match e.unwrap_inner() {
        EvalAltResult::ErrorTerminated(why, _) if why.is_string() => why.to_string(),
        _ => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A value nested past the limit is refused on its way to the host,
    /// instead of overflowing the stack converting it; one within it is not.
    #[test]
    fn a_deeply_nested_value_is_refused_not_a_crash() {
        let dir = crate::bittorrent::ScratchDir::new("rhai-deep");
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
    }

    /// A plugin is held to 64 MB, in one call or kept across many. Rhai's
    /// own size checks sum the strings in an array or map but not what a
    /// closure captured, which is how a script got past them; and what a call
    /// only used for a moment is given back when it ends.
    #[test]
    fn a_rhai_plugin_is_held_to_its_memory_ceiling() {
        let dir = crate::bittorrent::ScratchDir::new("rhai-mem");
        let path = dir.join("mem.rhai");
        std::fs::write(
            &path,
            r#"
            let keep = [];
            fn mb(i) { let s = "x"; for j in 0..20 { s += s; } s + i }
            fn burst(n) { let a = []; for i in 0..n { let big = mb(i); a.push(|| big); } a.len() }
            fn hold(i) { let big = mb(i); keep.push(|| big); keep.len() }
            fn release() { keep.clear(); 0 }
            "#,
        )
        .unwrap();
        let mut s = RhaiScript::load(&path, &[]).unwrap();
        let n = |i: i64| [serde_json::json!(i)];

        let err = s.eval("burst", &n(200)).unwrap_err();
        assert!(err.contains("more than 64 MB"), "{err}");
        assert_eq!(s.eval("burst", &n(20)).unwrap(), serde_json::json!(20), "the burst's memory was not given back");

        let stopped = (0..200).find_map(|i| s.eval("hold", &n(i)).err());
        let err = stopped.expect("200 MB kept across calls without a complaint");
        assert!(err.contains("more than 64 MB"), "{err}");
        // The refused call's own megabyte was given back, so the plugin can
        // still free what it kept, and then keep more again.
        s.eval("release", &[]).unwrap();
        assert!(s.held < 8 << 20, "{} bytes still on the bill after release", s.held);
        assert_eq!(s.eval("hold", &n(0)).unwrap(), serde_json::json!(1));
    }
}
