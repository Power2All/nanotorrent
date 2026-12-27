//! The maintenance flags, run as the program is run: `--version`, `--help`,
//! `--set`/`--get`, the web interface and database flags, `--portable`.
//!
//! A process test because what is being tested is the process - its exit
//! code, what it prints and where, and what it leaves on disk - and every one
//! of these flags opens the profile `Environment::create` picks, which a unit
//! test cannot point anywhere safe.
//!
//! Each test runs a portable copy of the binary in a folder of its own, with
//! HOME and XDG_DATA_HOME pointed into that folder as well, so neither the
//! profile nor the per-user folder of whoever runs the tests is read or
//! written - and the single-instance port is the copy's own, never 37549.
//!
//! Unix only, like the headless and benchmark tests: the Windows release build
//! is a GUI-subsystem program, and what it prints to a pipe is not what is
//! being tested here.
#![cfg(unix)]

mod common;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;

/// A copy of the program in a folder of its own, removed when it goes.
struct Copy {
    dir: PathBuf,
    exe: PathBuf,
    /// One copy at a time. The flags that write probe the copy's
    /// single-instance port, which is a hash of its folder into a range of a
    /// thousand: two copies probing at once could each see the other.
    _turn: std::sync::MutexGuard<'static, ()>,
}

static TURN: Mutex<()> = Mutex::new(());

impl Copy {
    /// A portable copy: `portable.txt` beside it, so its profile is `dir`.
    fn new(tag: &str) -> Copy {
        let copy = Copy::bare(tag);
        std::fs::write(copy.dir.join("portable.txt"), "").unwrap();
        copy
    }

    /// A copy that is not portable yet. Its per-user folder is inside `dir`
    /// too, through HOME and XDG_DATA_HOME.
    fn bare(tag: &str) -> Copy {
        let turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = std::env::temp_dir().join(format!("nt-cli-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("home")).unwrap();
        // The program finds its folder through /proc/self/exe, which is the
        // resolved path - so the one compared against here has to be too.
        let dir = dir.canonicalize().unwrap();
        let exe = dir.join("nanotorrent");
        common::install(Path::new(env!("CARGO_BIN_EXE_nanotorrent-gui")), &exe);
        Copy { dir, exe, _turn: turn }
    }

    /// The per-user profile folder this copy would use if it were not portable.
    fn user_profile(&self) -> PathBuf {
        self.dir.join("home").join("share").join("nanotorrent")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.exe);
        cmd.args(args)
            .env("HOME", self.dir.join("home"))
            .env("XDG_DATA_HOME", self.dir.join("home").join("share"))
            .env_remove("NANOTORRENT_PORTABLE")
            .env_remove("NANOTORRENT_CONSOLE")
            .env_remove("APPIMAGE")
            .env_remove("RUST_LOG")
            // No display, so no window could open if anything tried.
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY");
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).stdin(Stdio::null()).output().unwrap()
    }

    /// Run with `input` on stdin, the way `echo -n ... | nanotorrent` does.
    fn pipe(&self, args: &[&str], input: &[u8]) -> Output {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        child.wait_with_output().unwrap()
    }

    /// Run a flag that must succeed, and return what it printed.
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?} failed: {out:?}");
        stdout(&out)
    }

    /// Run a flag that must be refused as a usage error, and return stderr.
    fn refused(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?} was not refused: {out:?}");
        stderr(&out)
    }

    fn database(&self) -> PathBuf {
        self.dir.join("NanoTorrent.sqlite")
    }

    fn key(&self) -> PathBuf {
        self.dir.join("NanoTorrent.key")
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A string from one of the shipped translations.
fn translated(locale: &str, key: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("lang").join(format!("{locale}.json"));
    let text = std::fs::read_to_string(path).unwrap();
    let json: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap();
    json[key].as_str().unwrap_or_else(|| panic!("{locale} has no {key}")).to_owned()
}

/// What a running portable copy in `dir` looks like from outside: its
/// profile's lock held, and the port it listens on written beside it.
fn hold_profile(dir: &Path) -> (std::fs::File, std::net::TcpListener) {
    let lock = std::fs::File::create(dir.join("instance.lock")).unwrap();
    lock.lock().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std::fs::write(dir.join("instance.port"), listener.local_addr().unwrap().port().to_string()).unwrap();
    (lock, listener)
}

/// The value of one row of the `setting` table, read straight from the file.
fn stored(db: &Path, key: &str) -> Option<String> {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.query_row("SELECT value FROM setting WHERE key = ?1", [key], |r| r.get(0))
        .ok()
        .flatten()
}

// --- --version and --help ---------------------------------------------------

/// `--version` and `-V` print the version and stop, before anything opens a
/// profile: a version query must not create a database as a side effect.
#[test]
fn version_prints_the_version_and_touches_no_profile() {
    let copy = Copy::new("version");
    for flag in ["--version", "-V"] {
        let out = copy.ok(&[flag]);
        assert_eq!(out, format!("NanoTorrent {}\n", env!("CARGO_PKG_VERSION")), "{flag}");
    }
    assert!(!copy.database().exists(), "--version created a database");
}

/// `--help` and `-h` print the whole usage - every section, and every
/// setting by name - and exit successfully.
#[test]
fn help_lists_every_flag_and_setting() {
    let copy = Copy::new("help");
    let long = copy.ok(&["--help"]);
    assert_eq!(long, copy.ok(&["-h"]), "-h and --help differ");

    assert!(long.starts_with(&format!("NanoTorrent {}", env!("CARGO_PKG_VERSION"))), "{long}");
    for flag in [
        "--portable",
        "--reset-window",
        "--autostart",
        "--renderer",
        "--headless",
        "--log-level",
        "--list-settings",
        "--get NAME",
        "--set NAME VALUE",
        "--webui on|off",
        "--set-web-password",
        "--webui-status",
        "--plugins on|off",
        "--database-status",
        "--encrypt-database",
        "--decrypt-database",
        "--export-settings FILE",
        "--import-settings FILE",
        "--benchmark",
    ] {
        assert!(long.contains(flag), "--help does not mention {flag}:\n{long}");
    }
    for name in ["listen-port", "proxy-password", "web-tls-mode", "save-path", "color-error"] {
        assert!(long.contains(&format!("  {name} ")), "--help does not list the setting {name}");
    }
}

/// `--help` speaks the language the profile is set to.
#[test]
fn help_is_in_the_configured_language() {
    let copy = Copy::new("help-de");
    copy.ok(&["--set", "language", "de-DE"]);
    let help = copy.ok(&["--help"]);
    let german = translated("de-DE", "cli_portable_header");
    assert_ne!(german, translated("en-US", "cli_portable_header"));
    assert!(help.contains(&german), "--help is not in German:\n{help}");
}

/// A database that will not open must not stop `--help` from printing: it
/// falls back to English instead.
#[test]
fn help_prints_in_english_when_the_database_will_not_open() {
    let copy = Copy::new("help-broken");
    std::fs::write(copy.database(), b"this is not a database, not even close").unwrap();
    let help = copy.ok(&["--help"]);
    assert!(help.contains(&translated("en-US", "cli_portable_header")), "{help}");
}

// --- --set, --get, --list-settings ------------------------------------------

/// The round trip a script relies on: `--set` changes the value, says what it
/// is now, and `--get` and `--list-settings` read it back.
#[test]
fn set_get_and_list_round_trip() {
    let copy = Copy::new("set");
    assert_eq!(copy.ok(&["--get", "dht"]), "true\n");

    let set = copy.ok(&["--set", "dht", "off"]);
    assert!(set.starts_with("dht = false\n"), "{set}");
    assert!(set.contains(&translated("en-US", "cli_applies_note")), "{set}");
    assert_eq!(copy.ok(&["--get", "dht"]), "false\n");
    assert_eq!(stored(&copy.database(), "libtorrent.enable_dht").as_deref(), Some("false"));

    copy.ok(&["--set", "listen-port", "51413"]);
    assert_eq!(copy.ok(&["--get", "listen-port"]), "51413\n");
    copy.ok(&["--set", "proxy-type", "socks5"]);
    assert_eq!(copy.ok(&["--get", "proxy-type"]), "socks5\n");
    copy.ok(&["--set", "close-action", "exit"]);
    assert_eq!(copy.ok(&["--get", "close-action"]), "exit\n");

    let list = copy.ok(&["--list-settings"]);
    assert!(list.starts_with("Setting"), "{list}");
    let row = |name: &str| {
        list.lines()
            .find(|l| l.starts_with(&format!("{name} ")))
            .unwrap_or_else(|| panic!("{name} is not listed:\n{list}"))
            .to_owned()
    };
    assert!(row("dht").contains(" false "), "{}", row("dht"));
    assert!(row("listen-port").contains(" 51413 "), "{}", row("listen-port"));
    assert!(row("proxy-type").contains(" socks5 "), "{}", row("proxy-type"));
    assert!(list.contains("--get NAME shows one of these"), "{list}");
}

/// Every way of getting `--set`/`--get` wrong is a usage error - exit code 2,
/// a reason on stderr - and changes nothing.
#[test]
fn bad_settings_are_refused_with_a_reason() {
    let copy = Copy::new("set-bad");

    let err = copy.refused(&["--set", "dht", "maybe"]);
    assert!(err.contains("dht takes true or false"), "{err}");
    assert_eq!(copy.ok(&["--get", "dht"]), "true\n", "a refused value was stored");

    let err = copy.refused(&["--set", "no-such-thing", "1"]);
    assert!(err.contains("unknown setting 'no-such-thing'"), "{err}");
    assert!(err.contains("--set NAME VALUE"), "the usage is not shown: {err}");

    let err = copy.refused(&["--get", "no-such-thing"]);
    assert!(err.contains("unknown setting 'no-such-thing'"), "{err}");

    for args in [&["--get"][..], &["--set"], &["--set", "dht"]] {
        let err = copy.refused(args);
        assert!(err.contains("--set NAME VALUE"), "{args:?}: {err}");
    }

    let err = copy.refused(&["--set", "listen-port", "70000"]);
    assert!(err.contains("listen-port must be a number between 1 and 65535"), "{err}");
    let err = copy.refused(&["--set", "save-path", "/definitely/not/a/folder"]);
    assert!(err.contains("is not an existing directory"), "{err}");
}

/// Binding the web interface anywhere but loopback is allowed, with a note
/// that it is now reachable from elsewhere.
#[test]
fn an_exposed_web_address_is_pointed_out() {
    let copy = Copy::new("web-bind");
    let out = copy.ok(&["--set", "web-bind", "0.0.0.0"]);
    assert!(out.contains("0.0.0.0 is reachable from outside this machine"), "{out}");
    let out = copy.ok(&["--set", "web-bind", "127.0.0.1"]);
    assert!(!out.contains("reachable from outside"), "{out}");
    let err = copy.refused(&["--set", "web-bind", " "]);
    assert!(err.contains("web-bind must not be empty"), "{err}");
}

/// The one-run flags are taken out before the maintenance flags look at the
/// first argument - otherwise `--log-level warn --get dht` would not be a
/// `--get` at all, and would be handed to a running window as a torrent.
#[test]
fn run_flags_in_front_of_a_maintenance_flag_are_taken_out() {
    let copy = Copy::new("run-flags");
    let args = [
        "--log-level",
        "warn",
        "--renderer=gpu",
        "--reset-window",
        "--autostart",
        "--get",
        "dht",
    ];
    assert_eq!(copy.ok(&args), "true\n");
}

/// A renderer that is not one is a usage error, said before anything starts.
#[test]
fn an_unknown_renderer_is_refused() {
    let copy = Copy::new("renderer");
    let err = copy.refused(&["--renderer", "vulkan", "--get", "dht"]);
    assert!(err.contains("--renderer takes one of cpu, gpu"), "{err}");
    assert!(err.contains("\"vulkan\""), "{err}");
}

// --- the web interface and plugin flags --------------------------------------

/// The headless way to switch the web interface on: no password yet means a
/// warning rather than a success message, and `--webui-status` shows what is
/// configured.
#[test]
fn webui_on_without_a_password_says_it_will_not_listen() {
    let copy = Copy::new("webui");

    let status = copy.ok(&["--webui-status"]);
    assert!(status.contains("Enabled: false"), "{status}");
    assert!(status.contains("Password: NOT SET"), "{status}");
    assert!(status.contains("Bind address: "), "{status}");
    assert!(status.contains("Port: "), "{status}");

    let out = copy.ok(&["--webui", "on"]);
    assert!(out.contains("no password is set - it will not listen yet"), "{out}");
    assert!(copy.ok(&["--webui-status"]).contains("Enabled: true"));
    assert_eq!(copy.ok(&["--get", "web-enabled"]), "true\n");

    let out = copy.ok(&["--webui", "off"]);
    assert!(out.contains("Web interface disabled."), "{out}");
    assert!(copy.ok(&["--webui-status"]).contains("Enabled: false"));

    for args in [&["--webui"][..], &["--webui", "maybe"]] {
        let err = copy.refused(args);
        assert!(err.contains("--webui on|off"), "{args:?}: {err}");
    }
}

/// The password comes from stdin, piped: too short and empty are refused, a
/// line ending is not part of it, and once one is set `--webui on` says the
/// interface is on rather than warning.
#[test]
fn the_web_password_is_read_from_stdin_and_checked() {
    let copy = Copy::new("webpw");

    let out = copy.pipe(&["--set-web-password"], b"");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(stderr(&out).contains("refusing to set an empty password"), "{out:?}");

    // Seven characters and a Windows line ending: the ending is not counted,
    // so this is too short rather than nine characters long.
    let out = copy.pipe(&["--set-web-password"], b"abcdefg\r\n");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(stderr(&out).contains("at least 8 characters"), "{out:?}");
    assert!(copy.ok(&["--webui-status"]).contains("Password: NOT SET"));

    let out = copy.pipe(&["--set-web-password"], b"correct horse battery\n");
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("Web interface password updated."), "{out:?}");
    assert!(copy.ok(&["--webui-status"]).contains("Password: set"));

    // Stored as a hash, never as itself.
    let hash = stored(&copy.database(), "webui.password_hash").unwrap();
    assert!(!hash.contains("correct horse"), "the password is stored in the clear");

    let out = copy.ok(&["--webui", "on"]);
    assert!(out.contains("Web interface enabled."), "{out}");
}

/// `--plugins on` names the folder plugins are loaded from - this copy's -
/// because switching on a host with an empty folder looks like nothing.
#[test]
fn plugins_on_names_the_folder_to_put_them_in() {
    let copy = Copy::new("plugins");
    let out = copy.ok(&["--plugins", "on"]);
    assert!(out.contains(&copy.dir.join("plugins").display().to_string()), "{out}");
    assert_eq!(stored(&copy.database(), "plugins.enabled").as_deref(), Some("true"));

    let out = copy.ok(&["--plugins", "off"]);
    assert!(out.contains("Plugin host disabled."), "{out}");
    assert_eq!(stored(&copy.database(), "plugins.enabled").as_deref(), Some("false"));

    let err = copy.refused(&["--plugins", "sometimes"]);
    assert!(err.contains("--plugins on|off"), "{err}");
}

// --- database encryption, export and import ---------------------------------

/// Encrypting and decrypting from the command line: each says what it did,
/// the file on disk really changes form, the key file comes and goes with it,
/// settings survive both ways, and asking twice is "nothing to do".
#[test]
fn the_database_encrypts_and_decrypts_from_the_command_line() {
    let copy = Copy::new("db-crypt");
    copy.ok(&["--set", "theme", "dark"]);

    let status = copy.ok(&["--database-status"]);
    assert!(status.contains(&format!("Database: {}", copy.database().display())), "{status}");
    assert!(status.contains("Status: Not encrypted"), "{status}");
    assert!(status.contains("nanotorrent --encrypt-database"), "{status}");

    let out = copy.ok(&["--decrypt-database"]);
    assert!(out.contains("The database is not encrypted. Nothing to do."), "{out}");

    let out = copy.ok(&["--encrypt-database"]);
    assert!(out.contains("Database encrypted."), "{out}");
    assert!(out.contains(&copy.key().display().to_string()), "{out}");
    assert!(std::fs::read(copy.database()).unwrap().starts_with(b"NTSQLDB1"), "not sealed");
    assert!(copy.key().exists(), "no key file");

    let status = copy.ok(&["--database-status"]);
    assert!(status.contains("Status: Encrypted, unlocked automatically (XChaCha20-Poly1305)"), "{status}");
    assert!(status.contains(&format!("Key file: {}", copy.key().display())), "{status}");
    assert!(status.contains("owner-only permissions"), "{status}");

    let out = copy.ok(&["--encrypt-database"]);
    assert!(out.contains("already encrypted"), "{out}");
    // Still readable, and writable, through the key.
    assert_eq!(copy.ok(&["--get", "theme"]), "dark\n");
    copy.ok(&["--set", "theme", "light"]);

    let out = copy.ok(&["--decrypt-database"]);
    assert!(out.contains("Database decrypted."), "{out}");
    assert!(std::fs::read(copy.database()).unwrap().starts_with(b"SQLite format 3\0"));
    assert!(!copy.key().exists(), "the key file outlived the encryption");
    assert_eq!(stored(&copy.database(), "theme_id").as_deref(), Some("\"light\""));
    // Answered here, so the window does not ask again.
    assert_eq!(stored(&copy.database(), "database.encryption_prompted").as_deref(), Some("true"));
}

/// Another program listening on the port a portable copy used to hash its
/// folder to is not a running copy: the database flags still work, and the
/// program starts rather than handing its arguments to a stranger and
/// quitting. That collision really happened, with an editor's local server.
#[test]
fn another_program_on_the_old_port_is_not_a_running_copy() {
    let copy = Copy::new("stranger");
    let mut hash: u32 = 0x811c_9dc5;
    for byte in copy.dir.to_string_lossy().bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    let old = 37550 + (hash % 1000) as u16;
    let Ok(stranger) = std::net::TcpListener::bind(("127.0.0.1", old)) else {
        return; // Something holds it already - which proves the same point.
    };
    let file = copy.dir.join("out.json");
    copy.ok(&["--export-settings", file.to_str().unwrap()]);
    copy.ok(&["--import-settings", file.to_str().unwrap()]);
    copy.ok(&["--encrypt-database"]);
    drop(stranger);
}

/// The flags that rewrite the database refuse while this profile's
/// NanoTorrent is running - it would write its own copy back over the change.
/// The read-only ones still work.
#[test]
fn the_database_is_not_rewritten_under_a_running_copy() {
    let copy = Copy::new("db-running");
    copy.ok(&["--database-status"]);

    // Holding the copy's profile is what "running" looks like.
    let held = hold_profile(&copy.dir);

    let file = copy.dir.join("out.json");
    for args in [
        &["--encrypt-database"][..],
        &["--decrypt-database"],
        &["--import-settings", file.to_str().unwrap()],
    ] {
        let err = copy.refused(args);
        assert!(err.contains("NanoTorrent is running. Close it first"), "{args:?}: {err}");
    }
    assert!(!copy.key().exists(), "encrypted anyway");

    copy.ok(&["--database-status"]);
    copy.ok(&["--export-settings", file.to_str().unwrap()]);
    drop(held);
    copy.ok(&["--encrypt-database"]);
}

/// Settings move between profiles through a file: what was changed in one
/// arrives in the other, and the summary says how much.
#[test]
fn settings_export_from_one_profile_and_import_into_another() {
    let from = Copy::new("export");
    from.ok(&["--set", "theme", "dark"]);
    from.ok(&["--set", "proxy-password", "hunter2"]);
    let file = from.dir.join("settings.json");
    let out = from.ok(&["--export-settings", file.to_str().unwrap()]);
    assert!(out.contains(&format!("Settings written to {}", file.display())), "{out}");
    assert!(out.contains("are not in this file"), "{out}");

    let json = std::fs::read_to_string(&file).unwrap();
    assert!(json.contains("\"theme_id\": \"dark\""), "{json}");
    assert!(!json.contains("hunter2"), "the proxy password was exported");
    let moved = std::env::temp_dir().join(format!("nt-cli-settings-{}.json", std::process::id()));
    std::fs::write(&moved, &json).unwrap();
    drop(from);

    let to = Copy::new("import");
    let out = to.ok(&["--import-settings", moved.to_str().unwrap()]);
    let _ = std::fs::remove_file(&moved);
    assert!(out.starts_with("Imported "), "{out}");
    assert_eq!(to.ok(&["--get", "theme"]), "dark\n");
}

/// Export and import without a usable file are usage errors that name the
/// problem; a file that is not a settings export is refused as one.
#[test]
fn export_and_import_need_a_usable_file() {
    let copy = Copy::new("export-bad");
    for flag in ["--export-settings", "--import-settings"] {
        for args in [&[flag][..], &[flag, "--webui"]] {
            let err = copy.refused(args);
            assert!(err.contains(&format!("{flag} needs a file name")), "{args:?}: {err}");
        }
    }

    let missing = copy.dir.join("missing.json");
    let err = copy.refused(&["--import-settings", missing.to_str().unwrap()]);
    assert!(err.contains("reading") && err.contains("missing.json"), "{err}");

    let junk = copy.dir.join("junk.json");
    std::fs::write(&junk, "{\"hello\": true}").unwrap();
    let err = copy.refused(&["--import-settings", junk.to_str().unwrap()]);
    assert!(err.contains("this is not a NanoTorrent settings file"), "{err}");

    let nowhere = copy.dir.join("no-such-folder").join("out.json");
    let err = copy.refused(&["--export-settings", nowhere.to_str().unwrap()]);
    assert!(err.contains("writing") && err.contains("out.json"), "{err}");
}

/// A sealed database whose key file is gone is reported as exactly that,
/// rather than as a corrupt file.
#[test]
fn an_encrypted_database_without_its_key_says_so() {
    let copy = Copy::new("db-nokey");
    copy.ok(&["--encrypt-database"]);
    std::fs::remove_file(copy.key()).unwrap();
    let err = copy.refused(&["--database-status"]);
    assert!(err.contains("encrypted but its key file is missing"), "{err}");
}

// --- --portable ----------------------------------------------------------------

/// `--portable` writes the marker beside the program and the run carries on
/// in portable mode - the profile it opens is the copy's folder, not the
/// per-user one. Asked again, it says it already is.
#[test]
fn portable_switches_the_copy_for_good() {
    let copy = Copy::bare("portable");
    let out = copy.ok(&["--portable", "--webui-status"]);
    assert!(out.contains("NanoTorrent is portable now"), "{out}");
    assert!(out.contains(&copy.dir.display().to_string()), "{out}");
    assert!(out.contains("Enabled: false"), "the flag after --portable did not run: {out}");

    let marker = std::fs::read_to_string(copy.dir.join("portable.txt")).unwrap();
    assert!(marker.contains("Delete this file to go back"), "{marker}");
    assert!(copy.database().exists(), "the profile is not beside the program");
    assert!(!copy.user_profile().exists(), "the per-user profile was used");

    let out = copy.ok(&["--portable", "--get", "dht"]);
    assert!(out.contains("NanoTorrent is already portable"), "{out}");
    assert!(out.ends_with("true\n"), "{out}");
}

/// Without the marker the same copy uses the per-user folder - which is what
/// the marker is switching away from.
#[test]
fn without_the_marker_the_per_user_profile_is_used() {
    let copy = Copy::bare("not-portable");
    // Read-only: the single-instance probe is only made by the flags that
    // write, which would otherwise probe the per-user port.
    copy.ok(&["--get", "dht"]);
    assert!(copy.user_profile().join("NanoTorrent.sqlite").exists());
    assert!(!copy.database().exists());
}

/// A folder that cannot take the marker is refused with the reason, instead
/// of quietly carrying on with the ordinary profile.
#[test]
fn portable_in_a_read_only_folder_is_refused() {
    let copy = Copy::bare("portable-ro");
    let Some(_writable) = ReadOnly::new(&copy.dir) else { return };
    let out = copy.run(&["--portable", "--get", "dht"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let err = stderr(&out);
    assert!(err.contains("portable mode could not be switched on"), "{err}");
    assert!(err.contains("portable.txt"), "{err}");
    assert!(!copy.user_profile().exists(), "carried on with the per-user profile");
}

/// Makes a folder read-only until dropped. `None` when that does not stop
/// this process writing to it - running as root - where the tests that need
/// it have nothing to prove.
struct ReadOnly(PathBuf);

impl ReadOnly {
    fn new(dir: &Path) -> Option<ReadOnly> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let guard = ReadOnly(dir.to_path_buf());
        let probe = dir.join("probe");
        if std::fs::write(&probe, "").is_ok() {
            let _ = std::fs::remove_file(probe);
            return None;
        }
        Some(guard)
    }
}

impl Drop for ReadOnly {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

// --- startup failures ----------------------------------------------------------

/// A headless start whose database will not open stops with the reason on
/// stderr and exit code 1 - not a dialog, and not a silent exit.
#[test]
fn a_headless_start_with_a_broken_database_says_why() {
    let copy = Copy::new("broken");
    std::fs::write(copy.database(), vec![b'x'; 4096]).unwrap();
    let out = copy.run(&["--headless"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = stderr(&out);
    assert!(err.contains("NanoTorrent could not start:"), "{err}");
    assert!(!err.contains("probably encrypted"), "{err}");

    // With a key file beside it, the likely story is a damaged header.
    std::fs::write(copy.key(), [7u8; 32]).unwrap();
    let out = copy.run(&["--headless"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stderr(&out).contains("probably encrypted and its header has been damaged"), "{out:?}");
}

/// A new portable copy started headless with an ordinary profile on the
/// machine does not copy it unasked - there is nobody to ask - and says how
/// to bring it across instead.
///
/// The copy's folder is read-only, so the run stops at creating its own
/// database right after the message, rather than starting a session.
#[test]
fn a_new_headless_portable_copy_explains_how_to_bring_a_profile_across() {
    let copy = Copy::new("offer");
    let profile = copy.user_profile();
    std::fs::create_dir_all(&profile).unwrap();
    {
        let conn = rusqlite::Connection::open(profile.join("NanoTorrent.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE setting (key TEXT PRIMARY KEY, value TEXT, default_value TEXT);
             INSERT INTO setting VALUES ('locale_name', '\"en-US\"', NULL);",
        )
        .unwrap();
    }
    std::fs::write(profile.join("dht.json"), "{}").unwrap();
    let Some(_writable) = ReadOnly::new(&copy.dir) else { return };

    let out = copy.run(&["--headless"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let text = stdout(&out);
    assert!(text.contains("This portable copy starts with a new profile"), "{out:?}");
    assert!(text.contains(&profile.display().to_string()), "{text}");
    assert!(!copy.dir.join("dht.json").exists(), "the profile was copied unasked");

    // A profile that cannot be read is not offered at all.
    drop(_writable);
    std::fs::write(profile.join("NanoTorrent.sqlite"), b"garbage, not sqlite").unwrap();
    let Some(_writable) = ReadOnly::new(&copy.dir) else { return };
    let out = copy.run(&["--headless"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(!stdout(&out).contains("starts with a new profile"), "{out:?}");
}

/// Settings under which a session that starts cannot reach anything beyond
/// this machine: strict mode behind a SOCKS proxy on a loopback port nobody
/// listens on - which switches DHT, uTP, local discovery and UPnP off and
/// sends everything else nowhere - no update check, no GeoIP download, and a
/// listening port of its own rather than the 6881 a running client holds.
fn keep_it_local(copy: &Copy) {
    let free = || std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let (proxy, listen) = (free().to_string(), free().to_string());
    let data = copy.dir.join("data");
    std::fs::create_dir_all(&data).unwrap();
    for (name, value) in [
        ("check-updates", "off"),
        ("geoip", "off"),
        ("dht", "off"),
        ("lsd", "off"),
        ("pex", "off"),
        ("strict-network", "on"),
        ("proxy-type", "socks5"),
        ("proxy-host", "127.0.0.1"),
        ("proxy-port", &proxy),
        ("listen-port", &listen),
        ("save-path", data.to_str().unwrap()),
    ] {
        copy.ok(&["--set", name, value]);
    }
}

/// Headless, the web interface is the only way in, so one that cannot start
/// stops the run with the reason - rather than leaving a process running that
/// nothing can reach.
#[test]
fn a_headless_run_whose_web_interface_cannot_start_does_not_run() {
    let copy = Copy::new("headless-web");
    keep_it_local(&copy);
    copy.ok(&["--webui", "on"]);
    let out = copy.run(&["--headless"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = stderr(&out);
    assert!(err.contains("the web interface is the only way into a headless run"), "{err}");
    assert!(err.contains("no password set"), "{err}");
}

/// A launch that finds its profile held hands itself over. Headless,
/// that is a refusal, said out loud. A copy started by a restart waits for
/// the old one to let go instead - here the database is unreadable, so
/// getting as far as opening it is the proof it did not hand over.
#[test]
fn a_restarted_copy_waits_for_the_old_one_to_let_go() {
    let copy = Copy::new("restart");
    std::fs::write(copy.database(), vec![b'x'; 4096]).unwrap();
    let held = hold_profile(&copy.dir);

    let out = copy.run(&["--headless"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stderr(&out).contains("already running with this profile"), "{out:?}");

    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(1500));
        drop(held);
    });
    let start = std::time::Instant::now();
    let out = copy
        .command(&["--headless"])
        .env("NANOTORRENT_RESTARTED", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let took = start.elapsed();
    release.join().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = stderr(&out);
    assert!(!err.contains("already running"), "handed over instead of waiting: {err}");
    assert!(err.contains("NanoTorrent could not start"), "{err}");
    assert!(took >= std::time::Duration::from_millis(1200), "did not wait: {took:?}");
}

/// An AppImage runs from a read-only mount that moves on every launch, so
/// its portable marker and profile sit beside the AppImage file itself. A
/// relative APPIMAGE is not one the runtime set, and is ignored.
#[test]
fn an_appimage_keeps_its_portable_profile_beside_the_image() {
    let copy = Copy::bare("appimage");
    let beside = copy.dir.join("Applications");
    std::fs::create_dir_all(&beside).unwrap();
    std::fs::write(beside.join("portable.txt"), "").unwrap();

    let out = copy
        .command(&["--get", "dht"])
        .env("APPIMAGE", beside.join("NanoTorrent-x86_64.AppImage"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(beside.join("NanoTorrent.sqlite").exists(), "the profile is not beside the image");
    assert!(!copy.database().exists());
    assert!(!copy.user_profile().exists());

    let out = copy
        .command(&["--get", "dht"])
        .env("APPIMAGE", "Applications/NanoTorrent-x86_64.AppImage")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(copy.user_profile().join("NanoTorrent.sqlite").exists(), "a relative APPIMAGE was trusted");
}

// --- the console launcher ------------------------------------------------------

/// `nanotorrent-cli` beside a stand-in for the GUI binary: a shell script
/// that writes down what it was started with, then does `then`.
fn launcher(tag: &str, then: &str) -> (Copy, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let copy = Copy::bare(tag);
    let cli = copy.dir.join("nanotorrent-cli");
    common::install(Path::new(env!("CARGO_BIN_EXE_nanotorrent-cli")), &cli);
    let gui = copy.dir.join("nanotorrent-gui.exe");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"console=$NANOTORRENT_CONSOLE\" \"$@\" > \"$(dirname \"$0\")/seen\"\n{then}\n"
    );
    // Written beside it and installed, for the reason in common::install.
    let draft = copy.dir.join("gui.draft");
    std::fs::write(&draft, script).unwrap();
    std::fs::set_permissions(&draft, std::fs::Permissions::from_mode(0o755)).unwrap();
    common::install(&draft, &gui);
    (copy, cli)
}

fn seen(copy: &Copy) -> String {
    let path = copy.dir.join("seen");
    let start = std::time::Instant::now();
    while !path.exists() && start.elapsed() < std::time::Duration::from_secs(10) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    std::fs::read_to_string(path).unwrap_or_default()
}

/// A flag run is waited for, so the shell waits too: the arguments go
/// through as they are, the child is told a console is attached, and its exit
/// code comes back as the launcher's.
#[test]
fn the_launcher_waits_for_a_flag_run_and_returns_its_exit_code() {
    let (copy, cli) = launcher("launcher-flag", "exit 3");
    let out = Command::new(&cli).args(["--get", "dht"]).output().unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert_eq!(seen(&copy), "console=1\n--get\ndht\n");
}

/// A child that dies without an exit code is a failure, not a success.
#[test]
fn the_launcher_reports_a_killed_child_as_a_failure() {
    let (_copy, cli) = launcher("launcher-killed", "kill -9 $$");
    let out = Command::new(&cli).arg("--version").output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
}

/// A torrent, a bare launch or `--portable` opens the window, and holding
/// the console for the whole session would be worse than not waiting: the
/// launcher returns straight away.
#[test]
fn the_launcher_does_not_hold_the_console_for_a_window() {
    for (tag, args) in [
        ("launcher-file", &["file.torrent"][..]),
        ("launcher-bare", &[]),
        ("launcher-portable", &["--portable"]),
    ] {
        let (copy, cli) = launcher(tag, "sleep 5; exit 3");
        let start = std::time::Instant::now();
        // Not `output()`: the window would hold the pipes open, and that waits
        // for them rather than for the launcher.
        let status = Command::new(&cli)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(0), "{args:?}");
        assert!(start.elapsed() < std::time::Duration::from_secs(4), "{args:?} waited for the window");
        let expected: String = std::iter::once("console=1").chain(args.iter().copied()).map(|l| format!("{l}\n")).collect();
        assert_eq!(seen(&copy), expected, "{args:?}");
    }
}

/// No GUI binary beside it: said, with the path, and a failure.
#[test]
fn the_launcher_without_the_program_says_so() {
    let (copy, cli) = launcher("launcher-missing", "exit 0");
    std::fs::remove_file(copy.dir.join("nanotorrent-gui.exe")).unwrap();
    let out = Command::new(&cli).arg("--help").output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = stderr(&out);
    assert!(err.contains("cannot run") && err.contains("nanotorrent-gui.exe"), "{err}");
}
