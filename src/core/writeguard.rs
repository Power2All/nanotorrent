//! Places no torrent's files are written to, whoever chose the folder.
//!
//! The save folder comes from whoever adds or moves a torrent - the desktop,
//! the web interface, a plugin with `add` or `storage` - and the file names
//! from whoever made it. Together they can name any path this account can
//! write, and a file in the right one runs: a startup folder, a shell profile,
//! a DLL beside the program, a library in `plugins/lib` that approved plugins
//! import. This is the list of those places, asked by the engine for every
//! file it opens (patch 0032) and by the session for the moves it makes
//! itself.
//!
//! - NanoTorrent's own: the plugins, session and language folders, and any
//!   file directly in the profile folder or beside the program. Only
//!   *directly*: a portable copy keeps its profile beside the program, and a
//!   `Downloads` folder there is where its downloads belong.
//! - The system's: the hidden entries of the home folder (`.config`, `.ssh`,
//!   `.bashrc`, `.local`, ...), `~/Library` on macOS, `%APPDATA%` and
//!   `%LOCALAPPDATA%` on Windows, and the XDG config and data folders where
//!   they are set elsewhere. Except the temporary and cache folders, which
//!   are where an incomplete-downloads folder reasonably goes.
//!
//! Paths are compared as the system will resolve them: the part that exists
//! through `canonicalize` (symlinks followed, real case), the rest with `..`
//! applied, case-insensitively on Windows and macOS.

use std::path::{Component, Path, PathBuf};
use std::sync::RwLock;

use crate::core::environment::Environment;

#[derive(Default)]
struct Guard {
    /// NanoTorrent's own folders: nothing anywhere under them.
    own: Vec<PathBuf>,
    /// No file directly in these.
    flat: Vec<PathBuf>,
    /// Allowed even inside what follows.
    allowed: Vec<PathBuf>,
    /// The system's folders: nothing anywhere under them.
    system: Vec<PathBuf>,
    /// Nothing under their hidden entries. `HOME` and, on Windows, the real
    /// profile too: tools set `HOME` somewhere else, and `.ssh` is read from
    /// `%USERPROFILE%` either way.
    homes: Vec<PathBuf>,
}

static GUARD: RwLock<Guard> =
    RwLock::new(Guard { own: Vec::new(), flat: Vec::new(), allowed: Vec::new(), system: Vec::new(), homes: Vec::new() });

fn var(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute())
}

/// Work out the list for this profile and hand the engine the check.
pub fn install(env: &Environment) {
    set(for_profile(env));
    librqbit::storage::filesystem::set_write_guard(check);
}

/// The list for this profile on this machine, resolved.
fn for_profile(env: &Environment) -> Guard {
    let homes: Vec<PathBuf> = ["HOME", "USERPROFILE"].iter().filter_map(|v| var(v)).collect();
    let home = homes.first().cloned();
    let mut guard = Guard {
        own: vec![crate::plugins::plugin_dir(env), env.get_session_state_path(), env.get_lang_path()],
        flat: vec![env.get_application_data_path(), Environment::portable_root()],
        allowed: vec![std::env::temp_dir()],
        system: Vec::new(),
        homes: homes.clone(),
    };
    if let Some(exe) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        guard.flat.push(exe);
    }
    guard.allowed.extend(var("XDG_CACHE_HOME").or_else(|| home.as_ref().map(|h| h.join(".cache"))));
    guard.system.extend(["XDG_CONFIG_HOME", "XDG_DATA_HOME"].iter().filter_map(|v| var(v)));
    #[cfg(windows)]
    guard.system.extend(["APPDATA", "LOCALAPPDATA"].iter().filter_map(|v| var(v)));
    for home in &homes {
        // Not hidden, and still run: PowerShell's profile scripts, and the
        // ~/bin a Debian or Ubuntu login puts on the PATH.
        #[cfg(windows)]
        guard.system.extend([home.join(r"Documents\WindowsPowerShell"), home.join(r"Documents\PowerShell")]);
        #[cfg(unix)]
        guard.system.push(home.join("bin"));
        #[cfg(target_os = "macos")]
        guard.system.push(home.join("Library"));
    }

    guard.resolved()
}

fn set(guard: Guard) {
    *GUARD.write().unwrap_or_else(|e| e.into_inner()) = guard;
}

/// Whether a torrent's file may be written at `path`: `Err` says why not.
pub fn check(path: &Path) -> Result<(), String> {
    GUARD.read().unwrap_or_else(|e| e.into_inner()).check(&resolve(path))
}

impl Guard {
    /// Every folder resolved once, here, rather than on every check.
    fn resolved(mut self) -> Self {
        for list in [&mut self.own, &mut self.flat, &mut self.allowed, &mut self.system, &mut self.homes] {
            for p in list.iter_mut() {
                *p = resolve(p);
            }
        }
        // A temporary or cache folder set to the home folder, or above it or
        // a guarded one (`TMPDIR=$HOME`), would let everything below it in.
        let guarded: Vec<PathBuf> = self.homes.iter().chain(&self.system).cloned().collect();
        self.allowed.retain(|a| !guarded.iter().any(|g| below(g, a).is_some()));
        self
    }

    fn check(&self, path: &Path) -> Result<(), String> {
        let shown = path.display();
        if let Some(own) = self.own.iter().find(|o| below(path, o).is_some()) {
            return Err(format!("{shown} is in {}, which is NanoTorrent's own", own.display()));
        }
        if let Some(flat) = path.parent().and_then(|p| self.flat.iter().find(|f| below(p, f) == Some(0))) {
            return Err(format!("{shown} is directly in {}, beside the program or its profile", flat.display()));
        }
        if self.allowed.iter().any(|a| below(path, a).is_some()) {
            return Ok(());
        }
        if let Some(system) = self.system.iter().find(|s| below(path, s).is_some()) {
            return Err(format!("{shown} is in {}, where settings and programs live", system.display()));
        }
        for home in &self.homes {
            if let Some(first) = path.components().nth(home.components().count())
                && below(path, home).is_some()
                && first.as_os_str().as_encoded_bytes().starts_with(b".")
            {
                return Err(format!("{shown} is in a hidden folder of {}, where settings and startup programs live", home.display()));
            }
        }
        Ok(())
    }
}

/// How many components `path` goes below `root`, or `None` if it is not under
/// it at all.
fn below(path: &Path, root: &Path) -> Option<usize> {
    let mut parts = path.components();
    for want in root.components() {
        if !same(parts.next()?, want) {
            return None;
        }
    }
    Some(parts.count())
}

fn same(a: Component, b: Component) -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        a.as_os_str().to_string_lossy().to_lowercase() == b.as_os_str().to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

/// `path` as the system will resolve it when it is written: the longest part
/// that exists canonicalised, then the rest with `.` and `..` applied - which
/// a folder created on the way would do too, so `missing/../.config` is
/// `.config`.
fn resolve(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut base = absolute.as_path();
    let mut rest = Vec::new();
    let mut out = loop {
        if let Ok(real) = std::fs::canonicalize(base) {
            break real;
        }
        match (base.parent(), base.components().next_back()) {
            (Some(parent), Some(last)) => {
                rest.push(last);
                base = parent;
            }
            _ => break PathBuf::new(),
        }
    };
    for part in rest.into_iter().rev() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            // What Windows will create, not what was asked for: it drops a
            // trailing dot or space, and `name:stream` writes into `name`.
            // Compared as asked for, `lang.` would pass for a folder that is
            // not `lang` and then be created as `lang`.
            #[cfg(windows)]
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                let name = name.split(':').next().unwrap_or_default().trim_end_matches(['.', ' ']);
                out.push(name);
            }
            #[cfg(not(windows))]
            Component::Normal(name) => out.push(name),
            Component::RootDir | Component::Prefix(_) => out.push(part.as_os_str()),
            Component::CurDir => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nt-writeguard-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        resolve(&dir)
    }

    /// A guard for a made-up machine inside `root`: a home with a profile,
    /// downloads and a cache, and a portable copy beside it.
    fn guard(root: &Path) -> Guard {
        let home = root.join("home");
        let profile = home.join(".local/share/nanotorrent");
        let portable = root.join("portable");
        for dir in [home.join("Downloads"), profile.join("plugins/lib"), portable.join("Downloads"), home.join(".cache")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        Guard {
            own: vec![profile.join("plugins"), profile.join("session"), portable.join("plugins")],
            flat: vec![profile.clone(), portable.clone()],
            // The second is `TMPDIR=$HOME`, which must not open the home up.
            allowed: vec![home.join(".cache"), home.clone()],
            system: vec![root.join("appdata")],
            homes: vec![home],
        }
        .resolved()
    }

    #[test]
    fn downloads_go_where_downloads_go_and_nowhere_that_runs() {
        let root = scratch("places");
        let g = guard(&root);
        let ok = |p: &str| g.check(&resolve(&root.join(p)));

        for fine in [
            "home/Downloads/Show/ep1.mkv",
            "home/Videos/new/film.mkv",
            "home/.cache/incomplete/film.mkv",
            "portable/Downloads/film.mkv",
            "portable/Downloads/Show/ep1.mkv",
            // Hidden is a home folder's own entries, not any dot anywhere.
            "elsewhere/.config/x",
            "home/Downloads/.hidden/x",
        ] {
            assert_eq!(ok(fine), Ok(()), "{fine}");
        }
        for refused in [
            "home/.local/share/nanotorrent/plugins/lib/util.lua",
            "home/.local/share/nanotorrent/plugins/evil.rhai",
            "home/.local/share/nanotorrent/session/session.json",
            "portable/plugins/lib/util.lua",
            "portable/version.dll",
            "home/.config/autostart/evil.desktop",
            "home/.bashrc",
            "home/.ssh/authorized_keys",
            "home/.local/bin/ls",
            "home/.local/share/nanotorrent/NanoTorrent.sqlite",
            "appdata/Microsoft/Windows/Start Menu/Programs/Startup/evil.bat",
            // Walking round it does not help.
            "home/Downloads/../.config/autostart/evil.desktop",
            "home/missing/../.bashrc",
            "home/Downloads/../../portable/plugins/lib/util.lua",
        ] {
            assert!(ok(refused).is_err(), "{refused} was allowed");
        }
        // Windows drops a trailing dot or space and writes `name:stream`
        // into `name`, so these are the guarded folders there.
        #[cfg(windows)]
        for refused in ["portable/plugins./lib/util.lua", "portable/plugins /x.lua", "portable/plugins:x/y.lua", "home/.bashrc:x"] {
            assert!(ok(refused).is_err(), "{refused} was allowed");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The list this machine really gets, from its own environment.
    #[test]
    fn this_machines_list_guards_what_runs_here() {
        let root = scratch("real");
        let g = for_profile(&Environment::at(root.join("profile")));
        let ok = |p: PathBuf| g.check(&resolve(&p));
        let home = var("HOME").or_else(|| var("USERPROFILE")).expect("a home folder");

        assert_eq!(ok(home.join("Downloads/Show/ep1.mkv")), Ok(()));
        assert_eq!(ok(std::env::temp_dir().join("nt-incomplete/film.mkv")), Ok(()));
        assert_eq!(ok(root.join("profile/Downloads/film.mkv")), Ok(()));
        assert!(ok(root.join("profile/plugins/lib/util.lua")).is_err());
        assert!(ok(root.join("profile/session/session.json")).is_err());
        assert!(ok(root.join("profile/version.dll")).is_err());
        assert!(ok(home.join(".ssh/authorized_keys")).is_err());
        #[cfg(windows)]
        {
            let roaming = var("APPDATA").expect("%APPDATA%");
            let local = var("LOCALAPPDATA").expect("%LOCALAPPDATA%");
            assert!(ok(roaming.join(r"Microsoft\Windows\Start Menu\Programs\Startup\x.bat")).is_err());
            assert!(ok(local.join(r"Microsoft\WindowsApps\python.exe")).is_err());
            // Drive letters and folder names in any case are the same folder.
            let shouted = PathBuf::from(roaming.to_string_lossy().to_uppercase()).join("x.bat");
            assert!(ok(shouted).is_err());
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        assert!(ok(home.join(".config/autostart/x.desktop")).is_err());
        #[cfg(unix)]
        assert!(ok(home.join("bin/ls")).is_err());
        #[cfg(windows)]
        assert!(ok(home.join(r"Documents\WindowsPowerShell\profile.ps1")).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_into_a_guarded_folder_is_followed() {
        let root = scratch("link");
        let g = guard(&root);
        let link = root.join("home/Downloads/innocent");
        std::os::unix::fs::symlink(root.join("home/.local/share/nanotorrent/plugins/lib"), &link).unwrap();
        assert!(g.check(&resolve(&link.join("util.lua"))).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The engine asks too: a torrent saved where a guarded file would land is
    /// refused when it opens its files, whoever picked the folder.
    #[test]
    fn the_engine_refuses_a_guarded_folder() {
        let root = scratch("engine");
        let lib = root.join("plugins").join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        // Process-wide, but only this test's own folder is in the list.
        {
            let mut g = GUARD.write().unwrap();
            g.own.push(resolve(&root.join("plugins")));
        }
        librqbit::storage::filesystem::set_write_guard(check);

        // A single-file torrent named util.lua, saved into plugins/lib.
        let mut torrent = b"d4:infod6:lengthi1e4:name8:util.lua12:piece lengthi16384e6:pieces20:".to_vec();
        torrent.extend_from_slice(&[0u8; 20]);
        torrent.extend_from_slice(b"ee");

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let added = rt.block_on(async {
            let session = librqbit::Session::new_with_opts(
                root.clone(),
                librqbit::SessionOptions {
                    dht: None,
                    listen: None,
                    disable_trackers: true,
                    persistence: None,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            session
                .add_torrent(
                    librqbit::AddTorrent::from_bytes(torrent),
                    Some(librqbit::AddTorrentOptions {
                        output_folder: Some(lib.to_string_lossy().into_owned()),
                        overwrite: true,
                        ..Default::default()
                    }),
                )
                .await
                .map(|_| ())
        });
        let refused = !lib.join("util.lua").exists();
        GUARD.write().unwrap().own.retain(|p| !p.starts_with(&root));
        let _ = std::fs::remove_dir_all(&root);
        assert!(added.is_err(), "the add went through: {added:?}");
        assert!(refused, "util.lua was written into plugins/lib");
    }
}
