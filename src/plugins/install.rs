//! Putting a plugin in the folder without a file manager: from a file, from
//! a URL, and again when its author publishes a newer one.
//!
//! Installing is copying, after checks - nothing here grants anything. A
//! plugin that asks for permissions waits for approval in Preferences exactly
//! as one copied in by hand does, and an update that asks for different ones
//! waits again: approval is of a set, and the set changed.
//!
//! Two header lines beside `permissions:` make updates work:
//!
//!     -- version: 1.2.0
//!     -- update: https://example.org/myplugin.lua
//!
//! `update` is where the newest copy lives; the one there is installed when
//! its `version` is higher.

use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

use super::{Language, libs};
use crate::core::configuration::Configuration;

/// Largest plugin or translation file accepted.
pub const MAX_BYTES: usize = 1024 * 1024;

/// A plugin's header: the `key: value` lines in the comments before its
/// first line of code, in either comment style.
pub(super) fn header_lines(source: &str) -> impl Iterator<Item = (&str, &str)> {
    source
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map_while(|l| l.strip_prefix("//").or_else(|| l.strip_prefix("--")))
        .filter_map(|c| c.trim_start_matches(['/', '!', '-']).split_once(':'))
        .map(|(k, v)| (k.trim(), v.trim()))
}

/// A header line's value, the first for `key`.
pub fn header(source: &str, key: &str) -> Option<String> {
    header_lines(source)
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.to_owned())
        .filter(|v| !v.is_empty())
}

/// Whether version `a` is newer than `b`: dotted numbers compared as numbers,
/// so 1.10 is newer than 1.9. Anything after the numbers ("-beta") is
/// ignored; a missing version is older than any.
pub fn newer(a: &str, b: &str) -> bool {
    fn parts(v: &str) -> Vec<u64> {
        v.trim()
            .trim_start_matches(['v', 'V'])
            .split('.')
            .map_while(|p| {
                let digits: String = p.chars().take_while(char::is_ascii_digit).collect();
                digits.parse().ok()
            })
            .collect()
    }
    let (a, b) = (parts(a), parts(b));
    let len = a.len().max(b.len());
    let pad = |v: &[u64], i: usize| v.get(i).copied().unwrap_or(0);
    (0..len).map(|i| pad(&a, i).cmp(&pad(&b, i))).find(|o| o.is_ne()) == Some(std::cmp::Ordering::Greater)
}

/// Check a plugin and write it into `dir` as `file_name`, with its
/// translations beside it if there are any. Hands back the plugin's name.
///
/// Refused: a name that is not a bare word, anything but `.rhai` or `.lua`,
/// more than `MAX_BYTES`, text that is not UTF-8, a script that does not
/// compile, and a name another plugin in the folder already has in the other
/// language - one name is one plugin.
///
/// `replace` is for updates only. A fresh install never overwrites a plugin:
/// the approval stored for that name would carry over to whatever replaced
/// it, which is approval nobody gave - and from the web interface, a way
/// around the rule that it cannot approve anything.
pub fn install(
    dir: &Path,
    file_name: &str,
    bytes: &[u8],
    translations: Option<&[u8]>,
    replace: bool,
) -> Result<String, String> {
    let path = Path::new(file_name);
    // A name, not a path: whatever sent it does not get to say where it goes.
    if path.file_name().and_then(|n| n.to_str()) != Some(file_name) {
        return Err(format!("{file_name:?} is not a plugin name - letters, digits, _ and - only"));
    }
    let language = Language::of(path).ok_or("a plugin is a .rhai or a .lua file")?;
    let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_owned();
    if !libs::valid_name(&name) {
        return Err(format!("{name:?} is not a plugin name - letters, digits, _ and - only"));
    }
    if bytes.len() > MAX_BYTES {
        return Err(format!("larger than {MAX_BYTES} bytes"));
    }
    let source = std::str::from_utf8(bytes).map_err(|_| "not UTF-8 text")?;
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    let other = if extension == "lua" { "rhai" } else { "lua" };
    if dir.join(format!("{name}.{other}")).exists() {
        return Err(format!("{name}.{other} is already installed - one name is one plugin"));
    }
    if !replace && dir.join(format!("{name}.{extension}")).exists() {
        return Err(format!("{name}.{extension} is already installed - an update replaces it, an install does not"));
    }
    let translations = match translations {
        Some(t) if t.len() > MAX_BYTES => return Err(format!("its translations are larger than {MAX_BYTES} bytes")),
        Some(t) => match serde_json::from_slice::<serde_json::Value>(t) {
            Ok(serde_json::Value::Object(_)) => Some(t),
            _ => return Err(String::from("its translations are not a JSON object")),
        },
        None => None,
    };

    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    // Checked where it will live, under a name the loader skips, then moved
    // into place: a half-written or broken plugin is never in the folder.
    let target = dir.join(format!("{name}.{extension}"));
    let staged = dir.join(format!(".{name}.{extension}.new"));
    std::fs::write(&staged, source).map_err(|e| e.to_string())?;
    let broken = match language {
        Language::Rhai => super::rhai_host::RhaiScript::check(&staged),
        Language::Lua => super::lua_host::LuaScript::check(&target, source),
    };
    if let Some(err) = broken {
        let _ = std::fs::remove_file(&staged);
        return Err(err);
    }
    std::fs::rename(&staged, &target).map_err(|e| e.to_string())?;
    if let Some(t) = translations {
        std::fs::write(dir.join(format!("{name}_translations.json")), t).map_err(|e| e.to_string())?;
    }
    tracing::info!("installed plugin {name} into {}", dir.display());
    Ok(name)
}

/// A fresh install: never over a plugin that is there, and with no approval
/// left over from one of that name that was deleted while the client ran
/// (`prune_grants` only sweeps at start-up). Revoked before the file lands,
/// so no reload in between can see the new code with the old consent.
///
/// `held`: from the web interface, so it waits for approval on the desktop
/// even when it asks for nothing.
pub fn install_new(
    cfg: &Configuration,
    dir: &Path,
    file_name: &str,
    bytes: &[u8],
    translations: Option<&[u8]>,
    held: bool,
) -> Result<String, String> {
    let stem = Path::new(file_name).file_stem().and_then(|s| s.to_str()).unwrap_or_default();
    if libs::valid_name(stem) && !["rhai", "lua"].iter().any(|e| dir.join(format!("{stem}.{e}")).exists()) {
        super::revoke(cfg, stem);
        if held {
            super::set_held(cfg, stem, true);
        }
    }
    install(dir, file_name, bytes, translations, false)
}

/// Install a plugin file from disk.
pub fn install_file(cfg: &Configuration, dir: &Path, file: &Path) -> Result<String, String> {
    let bytes = read_capped(file)?;
    let file_name = file.file_name().and_then(|n| n.to_str()).ok_or("no file name")?;
    let translations = file.with_file_name(format!(
        "{}_translations.json",
        Path::new(file_name).file_stem().and_then(|s| s.to_str()).unwrap_or_default()
    ));
    let translations = translations.is_file().then(|| read_capped(&translations)).transpose()?;
    install_new(cfg, dir, file_name, &bytes, translations.as_deref(), false)
}

fn read_capped(path: &Path) -> Result<Vec<u8>, String> {
    let len = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    if len > MAX_BYTES as u64 {
        return Err(format!("larger than {MAX_BYTES} bytes"));
    }
    std::fs::read(path).map_err(|e| e.to_string())
}

/// Fetch `url`: the plugin, and `<name>_translations.json` beside it if the
/// server has one. Blocks - call it off the UI thread.
pub fn install_url(
    cfg: &Configuration,
    fetch: &dyn Fn(&str) -> Result<Vec<u8>, String>,
    dir: &Path,
    url: &str,
    held: bool,
) -> Result<String, String> {
    let parsed = secure(url)?;
    let file_name = parsed
        .path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|n| !n.is_empty())
        .ok_or("the URL does not end in a file name")?
        .to_owned();
    // Before fetching anything: a URL that is not a plugin is not worth a
    // request.
    Language::of(Path::new(&file_name)).ok_or("a plugin is a .rhai or a .lua file")?;
    let bytes = fetch(url)?;
    let stem = Path::new(&file_name).file_stem().and_then(|s| s.to_str()).unwrap_or_default();
    let translations = translations_beside(&parsed, stem, fetch);
    install_new(cfg, dir, &file_name, &bytes, translations.as_deref(), held)
}

/// Code is only fetched over HTTPS: over plain HTTP anyone on the way can
/// swap it, and an update that keeps the permission header keeps the approval.
fn secure(url: &str) -> Result<url::Url, String> {
    url::Url::parse(url)
        .ok()
        .filter(|u| u.scheme() == "https")
        .ok_or_else(|| String::from("plugins are only fetched over https://"))
}

/// `<stem>_translations.json` from the folder `url` is in, if it is there.
fn translations_beside(
    url: &url::Url,
    stem: &str,
    fetch: &dyn Fn(&str) -> Result<Vec<u8>, String>,
) -> Option<Vec<u8>> {
    fetch(url.join(&format!("{stem}_translations.json")).ok()?.as_str()).ok()
}

/// One plugin's update, done or not.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Update {
    pub name: String,
    pub from: String,
    pub to: String,
    /// Why it was not updated, if it was not.
    pub error: Option<String>,
}

/// Look for a newer copy of every plugin in `dir` that says where its updates
/// are, and install the ones that are newer. Only those come back - newer,
/// or failed. Blocks - call it off the UI thread.
pub fn update_all(fetch: &dyn Fn(&str) -> Result<Vec<u8>, String>, dir: &Path) -> Vec<Update> {
    let mut out = Vec::new();
    for path in super::discover(dir).unwrap_or_default() {
        let Ok(source) = std::fs::read_to_string(&path) else { continue };
        let Some(url) = header(&source, "update") else { continue };
        let name = super::stem(&path);
        let from = header(&source, "version").unwrap_or_default();
        let result = check_one(fetch, dir, &path, &url, &from);
        match result {
            Ok(Some(to)) => out.push(Update { name, from, to, error: None }),
            Ok(None) => {}
            Err(err) => out.push(Update { name, from, to: String::new(), error: Some(err) }),
        }
    }
    out
}

fn check_one(
    fetch: &dyn Fn(&str) -> Result<Vec<u8>, String>,
    dir: &Path,
    path: &Path,
    url: &str,
    from: &str,
) -> Result<Option<String>, String> {
    let parsed = secure(url)?;
    let bytes = fetch(url)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| "not UTF-8 text")?;
    let to = header(text, "version").ok_or("the copy there has no version: line")?;
    if !newer(&to, from) {
        return Ok(None);
    }
    // Installed under its own file name, whatever the URL is called: an
    // update replaces this plugin, it does not add another.
    let file_name = path.file_name().and_then(|n| n.to_str()).ok_or("no file name")?;
    let translations = translations_beside(&parsed, &super::stem(path), fetch);
    install(dir, file_name, &bytes, translations.as_deref(), true)?;
    Ok(Some(to))
}

/// Where plugins are fetched from by the functions above, with the session's
/// HTTP client (so the proxy setting holds) and the plugins' size cap.
pub fn fetcher(
    handle: tokio::runtime::Handle,
    cfg: &Configuration,
) -> Result<impl Fn(&str) -> Result<Vec<u8>, String> + Send + use<>, String> {
    // https all the way: a server redirecting to http would otherwise hand
    // over code the check on the first URL was there to protect.
    let https_only = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.url().scheme() != "https" {
            attempt.error("redirected away from https")
        } else if attempt.previous().len() >= 10 {
            attempt.error("too many redirects")
        } else {
            attempt.follow()
        }
    });
    let client = crate::core::http::builder(cfg)
        .and_then(|b| b.redirect(https_only).build())
        .map_err(|e| e.to_string())?;
    Ok(move |url: &str| match super::api::fetch_bytes(&handle, &client, url)? {
        (status, bytes) if (200..300).contains(&status) && bytes.len() <= MAX_BYTES => Ok(bytes),
        (status, _) if (200..300).contains(&status) => Err(format!("larger than {MAX_BYTES} bytes")),
        (status, _) => Err(format!("{url} answered {status}")),
    })
}

/// The plugin folder's staged leftovers, from an install that was cut off.
pub fn sweep(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') && name.ends_with(".new") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nanotorrent-install-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn headers_are_read_until_the_first_line_of_code() {
        let src = "-- permissions: read\n-- version: 1.2.0\n-- update: https://x.invalid/p.lua\nlocal a = 1\n-- version: 9";
        assert_eq!(header(src, "version").as_deref(), Some("1.2.0"));
        assert_eq!(header(src, "update").as_deref(), Some("https://x.invalid/p.lua"));
        assert_eq!(header("//! version: 2\nlet x = 1;", "version").as_deref(), Some("2"));
        assert_eq!(header("let x = 1;\n// version: 2", "version"), None);
    }

    #[test]
    fn versions_compare_as_numbers() {
        assert!(newer("1.10", "1.9"));
        assert!(newer("2", "1.99.99"));
        assert!(newer("1.0.1", "1.0"));
        assert!(newer("v1.2", ""));
        assert!(!newer("1.0", "1.0.0"));
        assert!(!newer("1.2-beta", "1.2"));
        assert!(!newer("0.9", "1.0"));
    }

    #[test]
    fn install_checks_before_it_writes() {
        let dir = scratch("checks");
        let ok = "-- version: 1\nfunction on_tick() end\n";
        assert_eq!(install(&dir, "good.lua", ok.as_bytes(), None, false), Ok(String::from("good")));
        assert!(dir.join("good.lua").is_file());

        for (file, body, why) in [
            ("bad name.lua", ok, "not a plugin name"),
            ("../escape.lua", ok, "not a plugin name"),
            ("x.py", ok, ".rhai or a .lua"),
            ("broken.lua", "function (", "broken.lua"),
            ("broken.rhai", "fn (", ""),
            ("good.rhai", "fn on_tick() {}", "already installed"),
            ("good.lua", ok, "an update replaces it"),
        ] {
            let err = install(&dir, file, body.as_bytes(), None, false).unwrap_err();
            assert!(err.contains(why), "{file}: {err}");
        }
        assert!(install(&dir, "big.lua", &vec![b' '; MAX_BYTES + 1], None, false).is_err());
        assert!(install(&dir, "bin.lua", b"\xff\xfe", None, false).is_err());
        assert!(install(&dir, "tr.lua", ok.as_bytes(), Some(b"[1]"), false).is_err());
        // Nothing refused was left behind, staged or otherwise.
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, vec!["good.lua"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn updates_install_only_what_is_newer() {
        let dir = scratch("updates");
        let v1 = "-- version: 1.0\n-- update: https://x.invalid/p/up.lua\nfunction on_tick() end\n";
        let same = "-- version: 1\n-- update: https://x.invalid/p/same.lua\nfunction on_tick() end\n";
        install(&dir, "up.lua", v1.as_bytes(), None, false).unwrap();
        install(&dir, "same.lua", same.as_bytes(), None, false).unwrap();
        install(&dir, "plain.lua", b"function on_tick() end", None, false).unwrap();

        let v2 = "-- version: 1.1\n-- update: https://x.invalid/p/up.lua\nfunction on_tick() end\n";
        let fetch = |url: &str| -> Result<Vec<u8>, String> {
            match url.split('?').next().unwrap() {
                "https://x.invalid/p/up.lua" => Ok(v2.as_bytes().to_vec()),
                "https://x.invalid/p/up_translations.json" => Ok(br#"{"en-US":{"a":"b"}}"#.to_vec()),
                "https://x.invalid/p/same.lua" => Ok(same.as_bytes().to_vec()),
                _ => Err(String::from("404")),
            }
        };
        let done = update_all(&fetch, &dir);
        assert_eq!(
            done,
            vec![Update { name: "up".into(), from: "1.0".into(), to: "1.1".into(), error: None }]
        );
        assert_eq!(std::fs::read_to_string(dir.join("up.lua")).unwrap(), v2);
        assert!(dir.join("up_translations.json").is_file());

        // A fresh install of a name already there is refused; under a new
        // name it goes in.
        let cfg = super::super::tests::test_cfg();
        let up = BTreeSet::from([super::super::Permission::Read]);
        super::super::grant(&cfg, "up", &up);
        assert!(install_url(&cfg, &fetch, &dir, "https://x.invalid/p/up.lua?x=1", false).unwrap_err().contains("update replaces"));
        assert_eq!(super::super::grants(&cfg).get("up"), Some(&up), "a refused install leaves the approval alone");
        // Deleted while the client runs, then installed again: whatever was
        // approved for the old file does not carry over to the new one.
        std::fs::remove_file(dir.join("up.lua")).unwrap();
        let installed = install_url(&cfg, &fetch, &dir, "https://x.invalid/p/up.lua?x=1", false);
        assert_eq!(installed, Ok(String::from("up")));
        assert_eq!(super::super::grants(&cfg).get("up"), None);
        assert!(dir.join("up_translations.json").is_file());
        assert!(install_url(&cfg, &fetch, &dir, "https://x.invalid/p/readme.txt", false).is_err());
        assert!(install_url(&cfg, &fetch, &dir, "http://x.invalid/p/new.lua", false).unwrap_err().contains("https"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// From the web interface, even a plugin asking for nothing waits for
    /// the desktop; from the desktop it runs. Approving releases it, and so
    /// does deleting it and installing it again from here.
    #[test]
    fn a_web_install_waits_for_the_desktop() {
        let dir = scratch("held");
        let cfg = super::super::tests::test_cfg();
        let code = b"function on_tick() end\n";
        let row = |name: &str| super::super::scan(&dir, &cfg).into_iter().find(|p| p.name == name).unwrap();

        assert_eq!(install_new(&cfg, &dir, "web.lua", code, None, true), Ok(String::from("web")));
        assert_eq!(install_new(&cfg, &dir, "desk.lua", code, None, false), Ok(String::from("desk")));
        assert!(!row("web").granted);
        assert!(row("desk").granted);
        let loaded = |cfg: &Configuration| {
            let scripts = vec![dir.join("web.lua"), dir.join("desk.lua")];
            super::super::load(|_| Vec::new(), cfg, &scripts).into_iter().map(|p| p.name).collect::<Vec<_>>()
        };
        assert_eq!(loaded(&cfg), ["desk"]);

        // Refused over a name that is there: the running plugin is not held.
        assert!(install_new(&cfg, &dir, "desk.lua", code, None, true).is_err());
        assert!(row("desk").granted);

        super::super::grant(&cfg, "web", &BTreeSet::new());
        assert!(row("web").granted);
        assert_eq!(loaded(&cfg), ["web", "desk"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Installing from a file brings the translations beside it along, and
    /// does not hold the plugin - someone at this machine chose the file. One
    /// over the size limit, or whose translations are, is refused before
    /// anything is copied.
    #[test]
    fn a_file_from_disk_brings_its_translations() {
        let from = scratch("from-disk");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::write(from.join("tool.lua"), "-- permissions: read\nfunction on_tick() end").unwrap();
        std::fs::write(from.join("tool_translations.json"), r#"{ "en-US": { "hi": "Hello" } }"#).unwrap();
        std::fs::write(from.join("bare.rhai"), "fn on_tick() {}").unwrap();
        std::fs::write(from.join("big.lua"), vec![b' '; MAX_BYTES + 1]).unwrap();
        std::fs::write(from.join("wordy.lua"), "function on_tick() end").unwrap();
        std::fs::write(from.join("wordy_translations.json"), vec![b' '; MAX_BYTES + 1]).unwrap();
        let dir = scratch("to-disk");
        let cfg = super::super::tests::test_cfg();

        assert_eq!(install_file(&cfg, &dir, &from.join("tool.lua")), Ok(String::from("tool")));
        assert!(dir.join("tool_translations.json").is_file(), "its translations stayed behind");
        assert_eq!(install_file(&cfg, &dir, &from.join("bare.rhai")), Ok(String::from("bare")));
        assert!(!dir.join("bare_translations.json").exists());
        let row = |name: &str| super::super::scan(&dir, &cfg).into_iter().find(|p| p.name == name).unwrap();
        assert!(row("bare").granted, "asks for nothing and was chosen here: it runs");
        assert!(!row("tool").granted, "asks for read: it waits for approval like any other");

        assert!(install_file(&cfg, &dir, &from.join("big.lua")).unwrap_err().contains("larger than"));
        assert!(install_file(&cfg, &dir, &from.join("wordy.lua")).unwrap_err().contains("larger than"));
        assert!(install_file(&cfg, &dir, &from.join("missing.lua")).is_err());
        assert!(!dir.join("big.lua").exists() && !dir.join("wordy.lua").exists());
        let _ = std::fs::remove_dir_all(&from);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A loopback server answering each path with a raw HTTP response, and
    /// recording what was asked for.
    fn raw_server(routes: Vec<(&'static str, Vec<u8>)>) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = asked.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut request = Vec::new();
                let mut buf = [0_u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let line = String::from_utf8_lossy(&request);
                let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
                let reply = routes
                    .iter()
                    .find(|(p, _)| *p == path)
                    .map(|(_, r)| r.clone())
                    .unwrap_or_else(|| b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec());
                log.lock().unwrap().push(path);
                let _ = stream.write_all(&reply);
            }
        });
        (base, asked)
    }

    fn ok_reply(body: &[u8]) -> Vec<u8> {
        let mut r = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
        r.extend_from_slice(body);
        r
    }

    /// The fetcher installs and updates use: it hands back a plugin's
    /// bytes, refuses one over the size limit and a status that is not
    /// success, and never follows a redirect away from https - the code at
    /// the plain-http address is not even requested.
    #[test]
    fn the_fetcher_takes_only_what_an_install_may() {
        let (base, asked) = raw_server(vec![
            ("/p.lua", ok_reply(b"function on_tick() end")),
            ("/big.lua", ok_reply(&vec![b' '; MAX_BYTES + 1])),
            (
                "/moved.lua",
                b"HTTP/1.1 302 Found\r\nLocation: /p2.lua\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            ),
            ("/p2.lua", ok_reply(b"function on_tick() end")),
        ]);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let cfg = super::super::tests::test_cfg();
        let fetch = fetcher(rt.handle().clone(), &cfg).unwrap();

        assert_eq!(fetch(&format!("{base}/p.lua")), Ok(b"function on_tick() end".to_vec()));
        assert!(fetch(&format!("{base}/big.lua")).unwrap_err().contains("larger than"));
        let missing = format!("{base}/missing.lua");
        assert_eq!(fetch(&missing), Err(format!("{missing} answered 404")));
        assert!(fetch(&format!("{base}/moved.lua")).is_err(), "followed a redirect to http");
        assert!(!asked.lock().unwrap().iter().any(|p| p == "/p2.lua"), "the http target was fetched");
    }

    /// An install cut off between writing the staged copy and moving it into
    /// place leaves a hidden `.name.ext.new` behind. The host sweeps those up
    /// before it loads anything, and leaves everything else alone.
    #[test]
    fn a_cut_off_install_leaves_nothing_behind() {
        let dir = scratch("sweep");
        std::fs::create_dir_all(&dir).unwrap();
        for name in [".half.lua.new", ".other.rhai.new", "kept.lua", ".hidden", "notes.new"] {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        sweep(&dir);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, [".hidden", "kept.lua", "notes.new"]);
        sweep(&dir.join("missing"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
