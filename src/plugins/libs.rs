//! Code plugins share: `<plugins>/lib/<name>.rhai` and `<name>.lua`.
//!
//! A Rhai plugin writes `import "name" as name;`, a Lua plugin
//! `local name = require("name")`. Either way the name is a bare word - no
//! folders, no dots, no extension - so a script can reach `lib/` and nothing
//! else on the disk. A library runs in the plugin that loaded it, with that
//! plugin's permissions and limits: sharing code shares nothing else.

use std::path::{Path, PathBuf};

use rhai::{Engine, EvalAltResult, Module, ModuleResolver, Position, Shared};

use super::install::MAX_BYTES;

/// The shared folder for the plugins in `plugin_dir`.
pub fn dir(plugin_dir: &Path) -> PathBuf {
    plugin_dir.join("lib")
}

/// A library or plugin name: letters, digits, `_` and `-`, up to 64.
pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The file for library `name` in `lib`, if the name is a bare word and the
/// file is there and small enough.
pub fn find(lib: &Path, name: &str, extension: &str) -> Result<PathBuf, String> {
    if !valid_name(name) {
        return Err(format!("{name:?} is not a library name - letters, digits, _ and - only"));
    }
    let path = lib.join(format!("{name}.{extension}"));
    match std::fs::metadata(&path) {
        // As large as an installed plugin may be.
        Ok(m) if m.is_file() && m.len() <= MAX_BYTES as u64 => Ok(path),
        Ok(m) if m.is_file() => Err(format!("library {name} is larger than {MAX_BYTES} bytes")),
        _ => Err(format!("no library {name} in {}", lib.display())),
    }
}

/// Rhai's `import`, limited to `lib/`. Replaces the default resolver, which
/// would load a `.rhai` file from anywhere a script could name.
pub struct LibResolver {
    lib: PathBuf,
    inner: rhai::module_resolvers::FileModuleResolver,
}

impl LibResolver {
    pub fn new(lib: PathBuf) -> Self {
        let inner = rhai::module_resolvers::FileModuleResolver::new_with_path_and_extension(&lib, "rhai");
        LibResolver { lib, inner }
    }
}

impl ModuleResolver for LibResolver {
    fn resolve(
        &self,
        engine: &Engine,
        source: Option<&str>,
        path: &str,
        pos: Position,
    ) -> Result<Shared<Module>, Box<EvalAltResult>> {
        match find(&self.lib, path, "rhai") {
            // The name, not the path found: the inner resolver joins it to
            // `lib/` itself, and `find` has made sure that is all it can do.
            Ok(_) => self.inner.resolve(engine, source, path, pos),
            Err(why) => Err(Box::new(EvalAltResult::ErrorModuleNotFound(why, pos))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_bare_names_reach_the_lib_folder() {
        for bad in ["", "../secret", "a/b", "a\\b", "/etc/passwd", "C:x", "x.lua", "a b", &"x".repeat(65)] {
            assert!(!valid_name(bad), "{bad:?} should not be a library name");
        }
        for good in ["util", "json-lite", "my_lib2"] {
            assert!(valid_name(good));
        }
    }

    #[test]
    fn rhai_imports_come_from_lib_and_nowhere_else() {
        let root = std::env::temp_dir().join(format!("nanotorrent-libs-{}", std::process::id()));
        let lib = dir(&root);
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join("util.rhai"), "fn twice(x) { x * 2 }").unwrap();
        // One level up from lib/, where `import "../outside"` would find it.
        std::fs::write(root.join("outside.rhai"), "fn twice(x) { x * 3 }").unwrap();

        let mut engine = Engine::new();
        engine.set_module_resolver(LibResolver::new(lib));
        assert_eq!(engine.eval::<i64>(r#"import "util" as u; u::twice(21)"#).unwrap(), 42);
        for escape in [r#"import "../outside" as o; o::twice(1)"#, r#"import "/etc/hosts" as o; 1"#, r#"import "missing" as o; 1"#] {
            let err = engine.eval::<i64>(escape).unwrap_err().to_string();
            assert!(err.contains("Module not found"), "{escape}: {err}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
