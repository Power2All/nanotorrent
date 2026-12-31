//! The plugin host as the program runs it: `reload` starting a real host
//! thread over an isolated session, its loop delivering session events, adds,
//! clicks and settings changes, and the watchdog giving up on a plugin that
//! does not come back.
//!
//! The other plugin tests call `load` and the handlers directly, which is the
//! dispatch logic without the thread, the channels and the timing around it -
//! where a host that loads the right plugins but never hears about anything
//! would still pass. Each test here holds `testing::Host`, so it has the
//! process-wide host to itself and leaves none running behind it.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::testing::{self, Host};
use super::{Permission, declared, disabled, grant, plugin_dir, set_enabled, ui};
use crate::bittorrent::session::live_tests::{Live, folder, make};
use crate::bittorrent::session::{AddParams, AddTorrentSource, SessionEvent};
use crate::bittorrent::torrent_create::TorrentVersion;
use crate::core::configuration::{Configuration, Label};
use crate::core::environment::Environment;

const PATIENCE: Duration = Duration::from_secs(30);

/// Poll until `found` answers, or fail naming what never happened.
fn until<T>(what: &str, found: impl Fn() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(v) = found() {
            return v;
        }
        assert!(start.elapsed() < PATIENCE, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The configuration and profile a host on `live` runs with: the isolated
/// session's database, plugins in `<profile>/plugins`, and each of `scripts`
/// written there and approved for exactly what it declares.
fn profile(live: &Live, scripts: &[(&str, &str)]) -> (Arc<Configuration>, Arc<Environment>) {
    let cfg = Arc::new(Configuration::new(live.db.clone()));
    let env = Arc::new(Environment::at(live.root.join("profile")));
    let dir = plugin_dir(&env);
    std::fs::create_dir_all(&dir).unwrap();
    for (file, source) in scripts {
        std::fs::write(dir.join(file), source).unwrap();
        let name = Path::new(file).file_stem().unwrap().to_string_lossy();
        grant(&cfg, &name, &declared(source).0);
    }
    (cfg, env)
}

/// The titles of a plugin's rows, which these plugins use as a log of what
/// reached them.
fn rows(plugin: &str) -> Vec<String> {
    ui::snapshot(plugin).map(|u| u.rows.into_iter().map(|r| r.title).collect()).unwrap_or_default()
}

/// Wait for a plugin to have logged a row starting with `prefix`.
fn logged(plugin: &str, prefix: &str) -> String {
    until(&format!("{plugin} to log {prefix:?} (it has {:?})", rows(plugin)), || {
        rows(plugin).into_iter().find(|r| r.starts_with(prefix))
    })
}

/// Lua that appends a line to the plugin's own rows.
const SEEN: &str = r#"
seen = {}
function note(text)
    seen[#seen + 1] = { id = tostring(#seen + 1), title = text }
    ui_rows(seen)
end
"#;

/// Everything the session tells the host reaches the plugins: an add is
/// put to `on_torrent_adding` first and what it answers is applied, a refusal
/// (with a reason, a bare `false` or `reject = true`) stops the add and
/// comes back as `on_error` naming the plugin, and the add, the duplicate,
/// the state change and the removal each arrive at their own handler. The
/// timer asked for with `tick_every` fires on time while all that goes on.
#[test]
fn a_running_host_hears_what_the_session_does() {
    let live = Live::start("plugin-host-events");
    let session = live.session.clone().unwrap();
    let gate = format!(
        "-- permissions: read, add, ui\n{SEEN}{}",
        r#"
note("loaded")
tick_every(5)
function on_session_start() note("start") end
function on_tick() note("tick") end
function on_torrent_adding(t)
    if t.name == "refused" then return { reject = "not this one" } end
    if t.name == "bare" then return false end
    if t.name == "flagged" then return { reject = true } end
    if t.name == "film" then return { label = "Films", paused = true } end
end
function on_torrent_added(hash, name) note("added " .. name) end
function on_torrent_duplicate(hash, name) note("again " .. name) end
function on_torrent_removed(hash, name) note("removed " .. name) end
function on_torrent_state(hash, name, old, new) note("state " .. name .. " " .. old .. " " .. new) end
function on_error(message) note("error " .. message) end
"#
    );
    let (cfg, env) = profile(&live, &[("gate.lua", &gate)]);
    cfg.upsert_label(&Label { id: -1, name: "Films".into(), ..Default::default() });
    let host = Host::start(session.clone(), cfg, env);
    logged("gate", "start");
    assert_eq!(rows("gate")[0], "loaded", "the top level runs before on_session_start");

    // Asked first, and its answer applied before the engine saw the torrent.
    let source = folder(&live.data().join("film"));
    let bytes = make(&source, TorrentVersion::V1);
    let hash = live.add(bytes.clone(), source.parent().unwrap(), true);
    live.wait(&hash, "the plugin's label and pause", |t| t.paused && t.label_name == "Films");
    logged("gate", "added film");

    // The same torrent again is its own event, not a second add.
    let add = |bytes: Vec<u8>| {
        session.add_torrent(
            AddTorrentSource::TorrentFileBytes(bytes),
            AddParams { start_torrent: true, ..Default::default() },
        )
    };
    add(bytes);
    logged("gate", "again film");

    // A refusal: no torrent, and the reason reaches on_error like any error.
    add(make(&folder(&live.data().join("refused")), TorrentVersion::V1));
    let error = logged("gate", "error ");
    assert!(error.contains("not this one"), "{error}");
    for name in ["bare", "flagged"] {
        add(make(&folder(&live.data().join(name)), TorrentVersion::V1));
        let error = until(&format!("{name} to be refused"), || {
            rows("gate").into_iter().find(|r| r.starts_with("error ") && r.contains(name))
        });
        assert!(error.contains("Gate"), "a refusal names the plugin that made it: {error}");
    }
    assert_eq!(session.torrents(&Default::default()).len(), 1, "a refused torrent was added");

    // A state change is polled for, so the poll has to have seen it paused
    // before it is resumed.
    std::thread::sleep(super::STATE_POLL + Duration::from_millis(500));
    session.resume(&hash);
    let state = logged("gate", "state film ");
    let words: Vec<&str> = state.split(' ').collect();
    assert!(words[2].ends_with("Paused") && !words[3].ends_with("Paused"), "from paused to running: {state}");
    // Five seconds after loading, which the wait above has passed.
    logged("gate", "tick");

    session.remove(&hash, false);
    logged("gate", "removed film");
    drop(host);
}

/// What Preferences changes reaches a running host without a restart: a
/// plugin switched off goes, a plugin edited to ask for more waits for
/// approval again, approving it brings it back, and switching plugins off
/// ends the host - after every plugin's `on_session_stop`, and taking their
/// windows and search engines with it.
#[test]
fn settings_changes_reach_a_running_host() {
    let live = Live::start("plugin-host-settings");
    let session = live.session.clone().unwrap();
    let a = "-- permissions: ui\nui_window('A')\nfunction on_ui_menu(id) ui_show() end";
    let b = "-- permissions: ui, search, data\nui_window('B')\nsearch_engine('B search')\nfunction on_session_stop() data_set('stopped', 'yes') end";
    let (cfg, env) = profile(&live, &[("a.lua", a), ("b.lua", b)]);
    let host = Host::start(session, cfg.clone(), env.clone());
    // Once the host is ours, so no other test's presenter replaces it.
    let opened = Arc::new(std::sync::Mutex::new(Vec::new()));
    {
        let opened = opened.clone();
        ui::set_presenter(|| {}, move |name| opened.lock().unwrap().push(name));
    }
    let windows = || ui::windows().into_iter().map(|w| w.name).collect::<Vec<_>>();
    let engines = || super::search::engines().into_iter().map(|e| e.plugin).collect::<Vec<_>>();
    until("both windows and b's engine", || (windows() == ["a", "b"] && engines() == ["b"]).then_some(()));

    // A click in the desktop's menu reaches the plugin, whose ui_show puts
    // its window on this screen.
    ui::post(ui::UiEvent::Menu { plugin: "a".into(), id: "open".into() });
    until("the window to be opened", || (*opened.lock().unwrap() == ["a"]).then_some(()));

    set_enabled(&cfg, "a", false);
    host.reload();
    until("a to go", || (windows() == ["b"]).then_some(()));

    // Asking for more is a different set from the one approved.
    let dir = plugin_dir(&env);
    let wider = b.replace("search, data", "search, data, network");
    std::fs::write(dir.join("b.lua"), &wider).unwrap();
    host.reload();
    until("b to wait for approval", || (windows().is_empty() && engines().is_empty()).then_some(()));
    grant(&cfg, "b", &declared(&wider).0);
    host.reload();
    until("b to be back", || (windows() == ["b"]).then_some(()));

    cfg.set(super::ENABLED_KEY, &false);
    host.reload();
    until("the host to stop", || (!testing::running()).then_some(()));
    assert!(windows().is_empty(), "a window outlived its host");
    assert!(engines().is_empty(), "a search engine outlived its host");
    let stored = cfg.get_persistent("plugins.data.b").unwrap_or_default();
    assert!(stored.contains("stopped"), "on_session_stop did not run: {stored:?}");
    drop(host);
}

/// A loopback server that takes one connection and answers it only when
/// told to, so a fetch can be held for as long as a test needs. Returns the
/// URL and the sender that releases it.
fn held_server() -> (String, std::sync::mpsc::Sender<()>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/slow", listener.local_addr().unwrap());
    let (release, released) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else { return };
        let mut buf = [0_u8; 1024];
        let _ = stream.read(&mut buf);
        let _ = released.recv();
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nlate");
    });
    (url, release)
}

/// The watchdog: a handler stuck in a host call past the limit gets its
/// plugin switched off and reported, the other plugins start again on a
/// fresh host, and when the stuck call does come back, the plugin's code
/// does nothing more - its next host call is refused.
#[test]
fn a_stuck_plugin_is_switched_off_and_the_others_start_again() {
    let live = Live::start("plugin-host-watchdog");
    let session = live.session.clone().unwrap();
    let (url, release) = held_server();
    let fine = r#"-- permissions: ui, data
function on_session_start()
    local n = tonumber(data_get("starts") or "0") + 1
    data_set("starts", tostring(n))
    ui_status_bar("fine started " .. n)
end"#;
    let stuck = format!(
        "-- permissions: network, ui\nfunction on_session_start()\n    http_get(\"{url}\")\n    ui_status_bar(\"stuck came back\")\nend"
    );
    let (cfg, env) = profile(&live, &[("fine.lua", fine), ("stuck.lua", &stuck)]);
    // The isolated session's proxy is the discard port; the fetch has to
    // reach the server here and wait on it.
    cfg.set("libtorrent.proxy_type", &0_i64);
    let events = session.subscribe();
    let host = Host::start(session, cfg.clone(), env);
    // Once the host is ours: the test before this one resets it on its way out.
    testing::STALL_MS.store(1_500, Ordering::SeqCst);

    until("the others to start again", || {
        ui::status_bar_text().contains("fine started 2").then_some(())
    });
    assert_eq!(disabled(&cfg), BTreeSet::from([String::from("stuck")]), "only the stuck plugin is off");
    let reported = until("the stall to be reported", || {
        events.try_iter().find_map(|e| match e {
            SessionEvent::Error(err) if err.key == Some("error_plugin_stalled") => Some(err.args),
            _ => None,
        })
    });
    assert_eq!(reported, ["Stuck", "1"], "named as the window names it, with the limit in seconds");
    assert!(testing::running(), "the replacement host is running");

    // Let the stuck call finish. What the plugin does next must not land.
    release.send(()).unwrap();
    std::thread::sleep(Duration::from_millis(1_000));
    assert!(!ui::status_bar_text().contains("stuck"), "{}", ui::status_bar_text());
    assert!(ui::status_bar_text().contains("fine started 2"), "the abandoned host cleared its replacement's surfaces");
    drop(host);
}

/// A plugin installed from the web waits for the desktop even when it asks
/// for nothing; the host loads everything else beside it, and approving it
/// brings it in on the next reload.
#[test]
fn a_held_plugin_waits_while_the_rest_run() {
    let live = Live::start("plugin-host-held");
    let session = live.session.clone().unwrap();
    let (cfg, env) = profile(&live, &[("here.lua", "-- permissions: ui\nfunction on_session_start() ui_window('Here') end")]);
    let dir = plugin_dir(&env);
    let name = super::install::install_new(&cfg, &dir, "web.lua", b"-- permissions: ui\nui_window('Web')", None, true);
    assert_eq!(name.as_deref(), Ok("web"));
    let host = Host::start(session, cfg.clone(), env);
    let windows = || ui::windows().into_iter().map(|w| w.name).collect::<Vec<_>>();
    // Drawn from on_session_start, which runs once everything has loaded.
    until("here to start", || (windows() == ["here"]).then_some(()));

    grant(&cfg, "web", &BTreeSet::from([Permission::Ui]));
    host.reload();
    until("the approved plugin to load", || (windows() == ["here", "web"]).then_some(()));
    drop(host);
}

/// The search plugin NanoTorrent ships, run by a real host: its indexes
/// become engines, which is what puts Search in the View menu.
#[test]
fn the_shipped_search_plugin_offers_its_indexes() {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let live = Live::start("plugin-host-search");
    let script = include_str!("../../docs/plugins/search.lua");
    let (cfg, env) = profile(&live, &[("search.lua", script)]);
    let host = Host::start(live.session.clone().unwrap(), cfg, env);
    let ids = || super::search::engines().into_iter().map(|e| e.id).collect::<Vec<_>>();
    until("the search plugin's engines", || ids().contains(&String::from("search/nyaa")).then_some(()));
    drop(host);
}
