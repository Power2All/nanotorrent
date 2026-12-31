//! Every host function, called by a real Rhai plugin and a real Lua plugin
//! against a real session, with what each one answered checked.
//!
//! The other plugin tests drive one function or one handler at a time, mostly
//! against stand-ins. These load a plugin the way `load` does - every
//! permission granted, the functions `api::host_functions` builds - and have
//! it call everything, so a function that answers the wrong shape, loses a
//! value between Rust and the language, or quietly stops doing its job is
//! caught in both languages at once.
//!
//! The session is the isolated one the session tests use: its own profile and
//! folders under the temp directory, no DHT, no discovery, nothing announced.
//! HTTP goes to a server on the loopback address started here.
//!
//! Two functions are not CALLED: `notify` would put a notification on the
//! desktop of whoever runs the tests, and `open` would launch whatever opens
//! the target. Both are checked to exist and to refuse a wrong argument -
//! which they do before doing anything.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::api::{self, Grant};
use super::lua_host::LuaScript;
use super::rhai_host::RhaiScript;
use super::{Permission, strings::Strings};
use crate::bittorrent::session::live_tests::{Live, copy_tree, folder, make};
use crate::bittorrent::torrent_create::TorrentVersion;
use crate::bittorrent::torrentstatus::State;
use crate::core::configuration::Configuration;

const PATIENCE: Duration = Duration::from_secs(30);

/// A magnet nobody will ever answer: there is no DHT and no tracker.
const MAGNET: &str = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Never";

const RHAI: &str = r#"
// `this` is the result map: a method call is how a Rhai function changes the
// map it was called on. Nothing is recorded as "<none>", so it is a value Lua
// can hold too.
fn put(k, v) {
    if type_of(v) == "()" { this[k] = "<none>"; } else { this[k] = v; }
}

fn exercise(ctx) {
    let r = #{};
    let hash = ctx.hash;

    // ---- no permission ----
    r.put("os", os());
    r.put("t", t("greeting", "World"));
    r.put("t@two", t("pair", "one", 2));
    r.put("t@missing", t("no_such_key"));
    r.put("log", log("every function, from Rhai"));
    r.put("now", now());
    r.put("tick_every", tick_every(1));
    r.put("parse_json", parse_json("{\"a\":[1,2],\"b\":\"x\",\"c\":null}"));
    r.put("parse_json@broken", parse_json("{nope"));
    r.put("parse_xml", parse_xml("<r x=\"1\"><i>hi</i><i>there</i></r>"));
    r.put("regex_match", regex_match("\\d+", "abc123"));
    r.put("regex_match@no", regex_match("\\d+", "abc"));
    r.put("regex_find", regex_find("\\d+", "abc123def"));
    r.put("regex_captures", regex_captures("(\\w+)=(\\w+)", "key=value"));
    r.put("ui_icon", ui_icon("M0 0h24v24H0z"));

    // ---- read ----
    r.put("torrents", torrents());
    r.put("torrent", torrent(hash));
    r.put("torrent@unknown", torrent("0000000000000000000000000000000000000000"));
    r.put("exists", exists(hash));
    r.put("exists@unknown", exists("0000000000000000000000000000000000000000"));
    r.put("files", files(hash));
    r.put("peers", peers(hash));
    r.put("trackers", trackers(hash));
    r.put("share_limits", share_limits(hash));
    r.put("magnet_uri", magnet_uri(hash));
    r.put("stream_url", stream_url(hash, 0));
    r.put("dht_nodes", dht_nodes());
    r.put("listen_port", listen_port());
    r.put("session_rates", session_rates());
    r.put("labels", labels());
    r.put("free_space", free_space(hash));
    r.put("piece_map", piece_map(hash, 8));
    r.put("speed_limits", speed_limits());

    // ---- control ----
    r.put("rename", rename(hash, "Renamed by a plugin"));
    r.put("torrent@renamed", torrent(hash).name);
    r.put("set_share_limits", set_share_limits(hash, 2.5, 90));
    r.put("share_limits@set", share_limits(hash));
    r.put("set_file_priority", set_file_priority(hash, 0, 2));
    r.put("files@priority", files(hash)[0].priority);
    r.put("queue_move", queue_move(hash, "bottom"));
    r.put("queue_move@nonsense", queue_move(hash, "sideways"));
    r.put("pause", pause(hash));
    r.put("torrent@paused", torrent(hash).paused);
    r.put("resume", resume(hash));
    r.put("reannounce", reannounce(hash));

    // ---- labels ----
    let id = create_label("Plugins");
    r.put("create_label", id);
    r.put("create_label@again", create_label("Plugins"));
    r.put("create_label@feeds", create_label("Feeds"));
    r.put("labels@created", labels());
    r.put("set_label", set_label(hash, id));
    r.put("torrent@labelled", torrent(hash).label);
    r.put("clear_label", clear_label(hash));
    r.put("torrent@cleared", torrent(hash).label);
    r.put("delete_label", delete_label(id));
    r.put("labels@deleted", labels());

    // ---- speed ----
    r.put("set_speed_limits", set_speed_limits(100, 50));
    r.put("set_alt_speed_limits", set_alt_speed_limits(10, 5));
    r.put("set_alt_speed", set_alt_speed(true));
    r.put("speed_limits@set", speed_limits());

    // ---- data ----
    r.put("data_set", data_set("colour", "blue"));
    r.put("data_get", data_get("colour"));
    r.put("data_keys", data_keys());
    r.put("data_remove", data_remove("colour"));
    r.put("data_get@removed", data_get("colour"));

    // ---- network ----
    r.put("http_get", http_get(ctx.text_url));
    r.put("http_get@file", http_get("file:///etc/passwd"));
    r.put("http_request", http_request(#{ url: ctx.text_url, method: "get", headers: #{ "X-Token": "abc" } }));
    r.put("resolve_magnet", resolve_magnet("not a magnet"));

    // ---- add ----
    r.put("add_magnet", add_magnet(ctx.magnet, ctx.elsewhere));
    r.put("add_torrent_file", add_torrent_file(ctx.bravo, ctx.elsewhere));
    r.put("add_torrent_file@garbage", add_torrent_file("***", ctx.elsewhere));
    r.put("add_torrent_url", add_torrent_url(ctx.torrent_url, #{ save_path: ctx.elsewhere, paused: true, label: "Feeds" }));

    // ---- execute ----
    r.put("run", run(ctx.program, ["--list"]));
    r.put("run@missing", run("no-such-program-anywhere-at-all", []));
    try { open(42); r.open = "called"; } catch (e) { r.open = e; }

    // ---- notify ----
    try { notify(1, 2); r.notify = "called"; } catch (e) { r.notify = e; }

    // ---- ui ----
    r.put("ui_window", ui_window("Every function"));
    r.put("ui_status", ui_status("All here"));
    r.put("ui_input", ui_input("Type here"));
    r.put("ui_buttons", ui_buttons([#{ id: "go", label: "Go" }]));
    r.put("ui_rows", ui_rows([#{ id: "1", title: "One", subtitle: "first", selected: true }]));
    r.put("ui_groups", ui_groups([#{ id: "g", title: "Group" }]));
    r.put("ui_file_menu", ui_file_menu([#{ id: "play", label: "Play" }]));
    r.put("ui_menu", ui_menu("Tools", [#{ id: "a", label: "A" }, #{ id: "b", label: "B" }]));
    r.put("ui_form", ui_form("first", "First", [#{ id: "x", label: "X" }]));
    r.put("ui_form_close", ui_form_close());
    r.put("ui_form@again", ui_form("cfg", "Settings", [#{ id: "mode", label: "Mode", kind: "choice", value: "b", options: "a\nb" }]));
    r.put("ui_configurable", ui_configurable(true));
    r.put("ui_show", ui_show());
    r.put("ui_torrent_menu", ui_torrent_menu([#{ id: "send", label: "Send" }]));
    r.put("ui_status_bar", ui_status_bar("Ready\nnow"));
    r.put("ui_details_tab", ui_details_tab("Every"));
    r.put("ui_details", ui_details(ctx.hash, [#{ label: "Pieces", value: 7 }, "not a row"]));
    r.put("ui_column", ui_column("Every"));
    let cells = #{};
    cells[ctx.hash] = "seen";
    r.put("ui_column_values", ui_column_values(cells));
    try { ui_column_values("x"); r.put("ui_column_values@wrong", "called"); } catch (e) { r.put("ui_column_values@wrong", e); }

    // ---- search ----
    r.put("search_engine", search_engine("Every engine", ["movies", "nonsense", "tv"]));
    r.put("search_results@outside", search_results([#{ name: "A", link: "magnet:?xt=urn:btih:a" }]));
    r
}

// Called as the engine of a running search, as on_search would be.
fn search_it(ctx) {
    let r = #{};
    r.put("search_results" + ctx.step, search_results([
        #{ name: "Ubuntu", link: "magnet:?xt=urn:btih:aa", size: "1.5 GB", seeds: 10, leechers: "3",
           desc_link: "https://example.invalid/u", pub_date: 1700000000 },
        #{ name: "Fedora", link: "https://example.invalid/f.torrent", size: 2048 },
        #{ name: "no link" },
    ]));
    r
}

// Several engines at once, in place of the one above: called last.
fn offer_it(ctx) {
    let r = #{};
    try { search_engines([#{ id: "a/b" }]); r.put("search_engines@slash", "called"); } catch (e) { r.put("search_engines@slash", e); }
    r.put("search_engines", search_engines([
        #{ id: "one", title: "One", categories: ["music"] },
        #{ id: "two", title: "Two" },
    ]));
    r
}

fn recheck_it(ctx) {
    let r = #{};
    r.put("recheck", recheck(ctx.hash));
    r
}

// One step at a time: each edit takes the torrent out of the engine and
// puts it back, so what it did is read in the next step, after the test has
// waited for that.
fn trackers_it(ctx) {
    let r = #{};
    let hash = ctx.hash;
    if ctx.step == "add" {
        r.put("add_tracker", add_tracker(hash, "http://127.0.0.1:9/announce", 0));
        r.put("add_tracker@refused", add_tracker(hash, "file:///etc/passwd", 0));
    } else if ctx.step == "edit" {
        r.put("trackers@added", trackers(hash));
        r.put("edit_tracker", edit_tracker(hash, "http://127.0.0.1:9/announce", "http://127.0.0.1:9/other"));
    } else if ctx.step == "remove" {
        r.put("trackers@edited", trackers(hash));
        r.put("remove_tracker", remove_tracker(hash, "http://127.0.0.1:9/other"));
    } else {
        r.put("trackers@removed", trackers(hash));
    }
    r
}

fn move_it(ctx) {
    let r = #{};
    r.put("move_storage", move_storage(ctx.hash, ctx.moved));
    r
}

fn locate_it(ctx) {
    let r = #{};
    r.put("set_location", set_location(ctx.hash, ctx.home));
    r
}

fn rename_it(ctx) {
    let r = #{};
    r.put("rename_folder@bad", rename_folder(ctx.hash, "../escape"));
    r.put("rename_folder", rename_folder(ctx.hash, "Alpha renamed"));
    r
}

fn remove_them(ctx) {
    let r = #{};
    r.put("remove", remove(ctx.hash));
    r.put("remove@files", remove(ctx.other, true));
    r
}
"#;

const LUA: &str = r#"
-- Nothing is recorded as "<none>": a nil would leave no key at all.
local function recorder()
    local r = {}
    return r, function(k, v)
        if v == nil then r[k] = "<none>" else r[k] = v end
    end
end

function exercise(ctx)
    local r, put = recorder()
    local hash = ctx.hash

    -- ---- no permission ----
    put("os", os())
    put("t", t("greeting", "World"))
    put("t@two", t("pair", "one", 2))
    put("t@missing", t("no_such_key"))
    put("log", log("every function, from Lua"))
    put("now", now())
    put("tick_every", tick_every(1))
    put("parse_json", parse_json('{"a":[1,2],"b":"x","c":null}'))
    put("parse_json@broken", parse_json("{nope"))
    put("parse_xml", parse_xml('<r x="1"><i>hi</i><i>there</i></r>'))
    put("regex_match", regex_match("\\d+", "abc123"))
    put("regex_match@no", regex_match("\\d+", "abc"))
    put("regex_find", regex_find("\\d+", "abc123def"))
    put("regex_captures", regex_captures("(\\w+)=(\\w+)", "key=value"))
    put("ui_icon", ui_icon("M0 0h24v24H0z"))

    -- ---- read ----
    put("torrents", torrents())
    put("torrent", torrent(hash))
    put("torrent@unknown", torrent("0000000000000000000000000000000000000000"))
    put("exists", exists(hash))
    put("exists@unknown", exists("0000000000000000000000000000000000000000"))
    put("files", files(hash))
    put("peers", peers(hash))
    put("trackers", trackers(hash))
    put("share_limits", share_limits(hash))
    put("magnet_uri", magnet_uri(hash))
    put("stream_url", stream_url(hash, 0))
    put("dht_nodes", dht_nodes())
    put("listen_port", listen_port())
    put("session_rates", session_rates())
    put("labels", labels())
    put("free_space", free_space(hash))
    put("piece_map", piece_map(hash, 8))
    put("speed_limits", speed_limits())

    -- ---- control ----
    put("rename", rename(hash, "Renamed by a plugin"))
    put("torrent@renamed", torrent(hash).name)
    put("set_share_limits", set_share_limits(hash, 2.5, 90))
    put("share_limits@set", share_limits(hash))
    put("set_file_priority", set_file_priority(hash, 0, 2))
    put("files@priority", files(hash)[1].priority)
    put("queue_move", queue_move(hash, "bottom"))
    put("queue_move@nonsense", queue_move(hash, "sideways"))
    put("pause", pause(hash))
    put("torrent@paused", torrent(hash).paused)
    put("resume", resume(hash))
    put("reannounce", reannounce(hash))

    -- ---- labels ----
    local id = create_label("Plugins")
    put("create_label", id)
    put("create_label@again", create_label("Plugins"))
    put("create_label@feeds", create_label("Feeds"))
    put("labels@created", labels())
    put("set_label", set_label(hash, id))
    put("torrent@labelled", torrent(hash).label)
    put("clear_label", clear_label(hash))
    put("torrent@cleared", torrent(hash).label)
    put("delete_label", delete_label(id))
    put("labels@deleted", labels())

    -- ---- speed ----
    put("set_speed_limits", set_speed_limits(100, 50))
    put("set_alt_speed_limits", set_alt_speed_limits(10, 5))
    put("set_alt_speed", set_alt_speed(true))
    put("speed_limits@set", speed_limits())

    -- ---- data ----
    put("data_set", data_set("colour", "blue"))
    put("data_get", data_get("colour"))
    put("data_keys", data_keys())
    put("data_remove", data_remove("colour"))
    put("data_get@removed", data_get("colour"))

    -- ---- network ----
    put("http_get", http_get(ctx.text_url))
    put("http_get@file", http_get("file:///etc/passwd"))
    put("http_request", http_request({ url = ctx.text_url, method = "get", headers = { ["X-Token"] = "abc" } }))
    put("resolve_magnet", resolve_magnet("not a magnet"))

    -- ---- add ----
    put("add_magnet", add_magnet(ctx.magnet, ctx.elsewhere))
    put("add_torrent_file", add_torrent_file(ctx.bravo, ctx.elsewhere))
    put("add_torrent_file@garbage", add_torrent_file("***", ctx.elsewhere))
    put("add_torrent_url", add_torrent_url(ctx.torrent_url, { save_path = ctx.elsewhere, paused = true, label = "Feeds" }))

    -- ---- execute ----
    put("run", run(ctx.program, { "--list" }))
    put("run@missing", run("no-such-program-anywhere-at-all", {}))
    local ok, err = pcall(open, 42)
    put("open", ok and "called" or tostring(err))

    -- ---- notify ----
    ok, err = pcall(notify, 1, 2)
    put("notify", ok and "called" or tostring(err))

    -- ---- ui ----
    put("ui_window", ui_window("Every function"))
    put("ui_status", ui_status("All here"))
    put("ui_input", ui_input("Type here"))
    put("ui_buttons", ui_buttons({ { id = "go", label = "Go" } }))
    put("ui_rows", ui_rows({ { id = "1", title = "One", subtitle = "first", selected = true } }))
    put("ui_groups", ui_groups({ { id = "g", title = "Group" } }))
    put("ui_file_menu", ui_file_menu({ { id = "play", label = "Play" } }))
    put("ui_menu", ui_menu("Tools", { { id = "a", label = "A" }, { id = "b", label = "B" } }))
    put("ui_form", ui_form("first", "First", { { id = "x", label = "X" } }))
    put("ui_form_close", ui_form_close())
    put("ui_form@again", ui_form("cfg", "Settings", { { id = "mode", label = "Mode", kind = "choice", value = "b", options = { "a", "b" } } }))
    put("ui_configurable", ui_configurable(true))
    put("ui_show", ui_show())
    put("ui_torrent_menu", ui_torrent_menu({ { id = "send", label = "Send" } }))
    put("ui_status_bar", ui_status_bar("Ready\nnow"))
    put("ui_details_tab", ui_details_tab("Every"))
    put("ui_details", ui_details(ctx.hash, { { label = "Pieces", value = 7 }, "not a row" }))
    put("ui_column", ui_column("Every"))
    put("ui_column_values", ui_column_values({ [ctx.hash] = "seen" }))
    ok, err = pcall(ui_column_values, "x")
    put("ui_column_values@wrong", ok and "called" or tostring(err))

    -- ---- search ----
    put("search_engine", search_engine("Every engine", { "movies", "nonsense", "tv" }))
    put("search_results@outside", search_results({ { name = "A", link = "magnet:?xt=urn:btih:a" } }))
    return r
end

function search_it(ctx)
    local r, put = recorder()
    put("search_results" .. ctx.step, search_results({
        { name = "Ubuntu", link = "magnet:?xt=urn:btih:aa", size = "1.5 GB", seeds = 10, leechers = "3",
          desc_link = "https://example.invalid/u", pub_date = 1700000000 },
        { name = "Fedora", link = "https://example.invalid/f.torrent", size = 2048 },
        { name = "no link" },
    }))
    return r
end

function offer_it(ctx)
    local r, put = recorder()
    local ok, err = pcall(search_engines, { { id = "a/b" } })
    put("search_engines@slash", ok and "called" or tostring(err))
    put("search_engines", search_engines({
        { id = "one", title = "One", categories = { "music" } },
        { id = "two", title = "Two" },
    }))
    return r
end

function recheck_it(ctx)
    local r, put = recorder()
    put("recheck", recheck(ctx.hash))
    return r
end

-- One step at a time: see the Rhai version.
function trackers_it(ctx)
    local r, put = recorder()
    local hash = ctx.hash
    if ctx.step == "add" then
        put("add_tracker", add_tracker(hash, "http://127.0.0.1:9/announce", 0))
        put("add_tracker@refused", add_tracker(hash, "file:///etc/passwd", 0))
    elseif ctx.step == "edit" then
        put("trackers@added", trackers(hash))
        put("edit_tracker", edit_tracker(hash, "http://127.0.0.1:9/announce", "http://127.0.0.1:9/other"))
    elseif ctx.step == "remove" then
        put("trackers@edited", trackers(hash))
        put("remove_tracker", remove_tracker(hash, "http://127.0.0.1:9/other"))
    else
        put("trackers@removed", trackers(hash))
    end
    return r
end

function move_it(ctx)
    local r, put = recorder()
    put("move_storage", move_storage(ctx.hash, ctx.moved))
    return r
end

function locate_it(ctx)
    local r, put = recorder()
    put("set_location", set_location(ctx.hash, ctx.home))
    return r
end

function rename_it(ctx)
    local r, put = recorder()
    put("rename_folder@bad", rename_folder(ctx.hash, "../escape"))
    put("rename_folder", rename_folder(ctx.hash, "Alpha renamed"))
    return r
end

function remove_them(ctx)
    local r, put = recorder()
    put("remove", remove(ctx.hash))
    put("remove@files", remove(ctx.other, true))
    return r
end
"#;

const NONE: &str = "<none>";

#[test]
fn every_function_answers_from_rhai() {
    every_function("rhai");
}

#[test]
fn every_function_answers_from_lua() {
    every_function("lua");
}

fn every_function(lang: &str) {
    let _hosts = super::testing::shared();
    let live = Live::start(&format!("every-{lang}"));
    let session = live.session.clone().unwrap();
    let cfg = Arc::new(Configuration::new(live.db.clone()));
    // The isolated session's proxy is the discard port. The engine read that
    // when it started; the plugins' HTTP client is built below, and goes
    // straight to the loopback server instead.
    cfg.set("libtorrent.proxy_type", &0_i64);

    let home = live.data().join("Alpha");
    let hash = live.seed(&folder(&home), TorrentVersion::V1);
    let bravo = make(&folder(&live.root.join("src-b").join("Bravo")), TorrentVersion::V1);
    let charlie = make(&folder(&live.root.join("src-c").join("Charlie")), TorrentVersion::V1);
    let elsewhere = live.root.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let moved = elsewhere.join("Alpha");
    let base = serve(vec![
        ("/hello.txt", b"hello from the server".to_vec()),
        ("/charlie.torrent", charlie),
    ]);

    // The plugin, and a catalogue beside it for `t`.
    let plugins = live.root.join("plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    let script = plugins.join(format!("every.{lang}"));
    std::fs::write(&script, if lang == "lua" { LUA } else { RHAI }).unwrap();
    std::fs::write(
        plugins.join("every_translations.json"),
        r#"{ "en-US": { "greeting": "Hello, {0}", "pair": "{0} and {1}" } }"#,
    )
    .unwrap();

    let name = format!("every-function-{lang}");
    let grant = Grant {
        name: name.clone(),
        perms: Permission::ALL.iter().copied().collect(),
        strings: Strings::load(&script, cfg.clone()),
        tick: Rc::new(Cell::new(None)),
    };
    let fns = api::host_functions(&session, &cfg, &grant);
    let mut call: Call = if lang == "lua" {
        let mut s = LuaScript::load(&script, LUA, &fns).expect("the Lua plugin did not load");
        Box::new(move |f, ctx| results(f, s.eval(f, &[ctx])))
    } else {
        let mut s = RhaiScript::load(&script, &fns).expect("the Rhai plugin did not load");
        Box::new(move |f, ctx| results(f, s.eval(f, &[ctx])))
    };

    let path = |p: &Path| p.to_string_lossy().into_owned();
    let ctx = json!({
        "hash": hash,
        "home": path(&home),
        "moved": path(&moved),
        "elsewhere": path(&elsewhere),
        "text_url": format!("{base}/hello.txt"),
        "torrent_url": format!("{base}/charlie.torrent"),
        "bravo": base64(&bravo),
        "magnet": MAGNET,
        "program": path(&std::env::current_exe().unwrap()),
    });

    let mut seen = call("exercise", ctx.clone());
    check_exercise(&seen, &hash, lang);
    assert_eq!(grant.tick.get(), Some(api::TICK_MIN), "tick_every did not reach the plugin's timer");
    check_ui(&name);
    assert_eq!(super::ui::details_sections(&hash)[0].rows.len(), 1, "the details were for this torrent");
    assert!(super::ui::details_sections("another")[0].rows.is_empty(), "the details were shown for any torrent");

    // As the engine of a search: rows land in it while it runs, and once it
    // is stopped the answer says to stop fetching.
    let search = super::search::begin("ubuntu", &name);
    let r = super::search::as_current(search, &name, || call("search_it", json!({ "step": "" })));
    assert_eq!(r["search_results"], json!(true), "{lang}: search_results inside a search");
    let found = super::search::get(search).unwrap().results;
    assert_eq!(found.len(), 2, "{lang}: a row without a link is not a result");
    assert_eq!(
        (found[0].name.as_str(), found[0].size, found[0].seeds, found[0].leechers, found[0].pub_date),
        ("Ubuntu", 1_610_612_736, 10, 3, 1_700_000_000)
    );
    assert_eq!((found[0].engine.as_str(), found[0].engine_title.as_str()), (name.as_str(), "Every engine"));
    assert_eq!((found[1].size, found[1].seeds, found[1].desc_link.as_str()), (2048, -1, ""));
    super::search::stop(search);
    let r = super::search::as_current(search, &name, || call("search_it", json!({ "step": "@stopped" })));
    assert_eq!(r["search_results@stopped"], json!(false), "{lang}: a stopped search still took rows");
    seen.extend(r);

    // Several engines, each by its own id, in place of the one it had.
    let r = call("offer_it", json!({}));
    let said = r["search_engines@slash"].as_str().unwrap_or_default();
    assert!(said.contains("without a '/'"), "{lang}: search_engines said {said:?}");
    let mine: Vec<(String, String, String, Vec<String>)> = super::search::engines()
        .into_iter()
        .filter(|e| e.plugin == name)
        .map(|e| (e.id, e.name, e.title, e.categories))
        .collect();
    let s = |t: &str| t.to_owned();
    assert_eq!(
        mine,
        [
            (format!("{name}/one"), s("one"), s("One"), vec![s("all"), s("music")]),
            (format!("{name}/two"), s("two"), s("Two"), vec![s("all")]),
        ],
        "{lang}"
    );
    seen.extend(r);

    // What was added arrives in its own time.
    let (bravo, charlie) = until("the torrents the plugin added", || {
        let all = session.torrents(&session.label_names());
        // Past checking: until then a torrent added paused is not yet
        // reported as paused.
        let named = |n: &str| {
            all.iter()
                .find(|t| t.name == n && !matches!(t.state, State::Unknown | State::CheckingFiles))
                .cloned()
        };
        Some((named("Bravo")?, named("Charlie")?))
    });
    // The label is written once the engine has the torrent, a moment after it
    // first shows.
    live.wait(&charlie.info_hash, "add_torrent_url's paused and label options", |t| {
        t.paused && t.label_name == "Feeds"
    });
    assert_eq!(Path::new(&bravo.save_path), elsewhere.join("Bravo"), "add_torrent_file ignored its folder");
    assert!(session.exists("0123456789abcdef0123456789abcdef01234567"), "add_magnet added nothing");

    // Trackers on Charlie, which nothing else touches: each edit takes the
    // torrent out of the engine and puts it back, and a call made meanwhile
    // would find no torrent.
    let mut r = Results::new();
    for step in ["add", "edit", "remove", "read"] {
        let id = session.engine_id(&charlie.info_hash);
        r.extend(call("trackers_it", json!({ "hash": charlie.info_hash, "step": step })));
        if step != "read" {
            readded(&session, &charlie.info_hash, id, &format!("the tracker {step}"));
        }
    }
    let eq = |k: &str, want: Value| assert_eq!(r[k], want, "{lang}: {k}");
    eq("add_tracker", json!(true));
    eq("add_tracker@refused", json!(false));
    eq("trackers@added", json!([{ "url": "http://127.0.0.1:9/announce", "tier": 0 }]));
    eq("edit_tracker", json!(true));
    eq("trackers@edited", json!([{ "url": "http://127.0.0.1:9/other", "tier": 0 }]));
    eq("remove_tracker", json!(NONE));
    assert!(empty(&r["trackers@removed"]), "{lang}: remove_tracker");
    seen.extend(r);
    let renamed = session.torrent(&hash).unwrap();
    assert!(!renamed.paused, "resume did not undo pause");
    assert_eq!(renamed.name, "Renamed by a plugin");

    // A recheck takes the torrent out of the session and puts it back, so it
    // has a turn of its own: anything called meanwhile would find no torrent.
    let id = session.engine_id(&hash);
    seen.extend(call("recheck_it", ctx.clone()));
    assert_eq!(seen["recheck"], NONE);
    readded(&session, &hash, id, "the recheck");
    live.wait(&hash, "the recheck to finish", |t| t.progress >= 1.0 && t.state == State::Uploading);

    // ---- storage: moved, put back by hand and pointed at, then renamed ----
    let id = session.engine_id(&hash);
    seen.extend(call("move_it", ctx.clone()));
    assert_eq!(seen["move_storage"], NONE);
    readded(&session, &hash, id, "the move");
    until("the data to move", || moved.join("sub/b.bin").exists().then_some(()));
    live.wait(&hash, "seeding from the new folder", |t| {
        Path::new(&t.save_path) == moved && t.progress >= 1.0 && t.state == State::Uploading
    });
    assert!(!home.join("a.bin").exists(), "move_storage left the data behind");

    // Copied back by hand, and the torrent pointed at the copy. A copy, not a
    // rename: the engine still has the moved files open, and Windows will not
    // rename a folder holding open files.
    copy_tree(&moved, &home);
    let id = session.engine_id(&hash);
    seen.extend(call("locate_it", ctx.clone()));
    assert_eq!(seen["set_location"], NONE);
    readded(&session, &hash, id, "set_location");
    live.wait(&hash, "seeding from where the data was put", |t| {
        Path::new(&t.save_path) == home && t.progress >= 1.0 && t.state == State::Uploading
    });

    seen.extend(call("rename_it", ctx.clone()));
    assert_eq!(seen["rename_folder@bad"], false, "a path was taken as a folder name");
    assert_eq!(seen["rename_folder"], true);
    let new_home = live.data().join("Alpha renamed");
    assert!(new_home.join("sub/b.bin").exists(), "rename_folder said yes and renamed nothing");
    live.wait(&hash, "seeding from the renamed folder", |t| {
        t.progress >= 1.0 && t.state == State::Uploading
    });

    let ctx = json!({ "hash": hash, "other": bravo.info_hash });
    seen.extend(call("remove_them", ctx));
    assert_eq!(seen["remove"], NONE);
    assert_eq!(seen["remove@files"], NONE);
    until("both torrents to go", || {
        (!session.exists(&hash) && !session.exists(&bravo.info_hash)).then_some(())
    });
    assert!(new_home.join("a.bin").exists(), "remove(hash) deleted the files");

    // Every function the plugin was given has been called, and nothing was
    // recorded under a name that is not one: a function added to the API
    // fails here until this test calls it.
    let given: BTreeSet<&str> = fns.iter().map(|f| f.name).collect();
    let called: BTreeSet<&str> = seen.keys().map(|k| k.split('@').next().unwrap()).collect();
    let missed: Vec<_> = given.difference(&called).collect();
    let unknown: Vec<_> = called.difference(&given).collect();
    assert!(missed.is_empty(), "{lang}: never called {missed:?}");
    assert!(unknown.is_empty(), "{lang}: recorded results for {unknown:?}, which no plugin is given");
    assert_eq!(given.len(), fns.len(), "a function name is registered twice");

    drop(call);
    super::ui::update(&name, |ui| *ui = Default::default());
    super::search::unregister(&name);
}

/// What a plugin recorded: each function's name, with `@what` for a second
/// call, and its answer.
type Results = BTreeMap<String, Value>;

/// A script function by name, called with one context map.
type Call = Box<dyn FnMut(&str, Value) -> Results>;

/// What one script function returned, as a map of results.
fn results(func: &str, out: Result<Value, String>) -> Results {
    match out.unwrap_or_else(|e| panic!("{func} failed: {e}")) {
        Value::Object(map) => map.into_iter().collect(),
        other => panic!("{func} returned {other} rather than its results"),
    }
}

/// An empty list. Lua has one table type, so an empty one may come back as
/// either shape.
fn empty(v: &Value) -> bool {
    v.as_array().is_some_and(Vec::is_empty) || v.as_object().is_some_and(|m| m.is_empty())
}

/// A field that is null or absent: Lua drops a nil from a table.
fn nothing(map: &Value, key: &str) -> bool {
    map.get(key).is_none_or(Value::is_null)
}

fn check_exercise(r: &Results, hash: &str, lang: &str) {
    let get = |k: &str| r.get(k).unwrap_or_else(|| panic!("{lang}: no result for {k}"));
    let eq = |k: &str, want: Value| assert_eq!(get(k), &want, "{lang}: {k}");

    // ---- no permission ----
    let os = match std::env::consts::OS {
        "windows" => "windows",
        "macos" => "macos",
        _ => "linux",
    };
    eq("os", json!(os));
    eq("t", json!("Hello, World"));
    eq("t@two", json!("one and 2"));
    eq("t@missing", json!("no_such_key"));
    eq("log", json!(NONE));
    assert!(get("now").as_i64().unwrap() > 1_700_000_000, "{lang}: now is not a Unix time");
    eq("tick_every", json!(api::TICK_MIN.as_secs()));
    let parsed = get("parse_json");
    assert_eq!(parsed["a"], json!([1, 2]), "{lang}: parse_json array");
    assert_eq!(parsed["b"], json!("x"), "{lang}: parse_json string");
    assert!(nothing(parsed, "c"), "{lang}: parse_json null");
    eq("parse_json@broken", json!(NONE));
    let xml = get("parse_xml");
    assert_eq!(xml["tag"], json!("r"), "{lang}: parse_xml tag");
    assert_eq!(xml["attrs"]["x"], json!("1"), "{lang}: parse_xml attribute");
    assert_eq!(xml["children"][1]["text"], json!("there"), "{lang}: parse_xml children");
    eq("regex_match", json!(true));
    eq("regex_match@no", json!(false));
    eq("regex_find", json!("123"));
    eq("regex_captures", json!(["key=value", "key", "value"]));
    eq("ui_icon", json!(NONE));

    // ---- read ----
    let list = get("torrents").as_array().expect("torrents is a list");
    assert_eq!(list.len(), 1, "{lang}: torrents");
    assert_eq!(list[0]["hash"], json!(hash));
    let t = get("torrent");
    assert_eq!(t["hash"], json!(hash));
    assert_eq!(t["name"], json!("Alpha"));
    assert_eq!(t["progress"].as_f64(), Some(1.0), "{lang}: progress");
    assert_eq!(t["paused"], json!(false));
    assert_eq!(t["state"], json!("Uploading"));
    assert_eq!(t["size"].as_i64(), Some(40_000 + 70_001 + 5), "{lang}: size");
    assert_eq!(t["remaining"].as_i64(), Some(0), "{lang}: remaining");
    for field in ["save_path", "label", "ratio", "downloaded", "uploaded", "download_rate", "upload_rate", "peers", "seeds", "queue_position"] {
        assert!(t.get(field).is_some(), "{lang}: torrent has no {field}");
    }
    eq("torrent@unknown", json!(NONE));
    eq("exists", json!(true));
    eq("exists@unknown", json!(false));
    let files = get("files").as_array().expect("files is a list");
    assert_eq!(files.len(), 3, "{lang}: files");
    let mut lengths: Vec<i64> = files.iter().map(|f| f["length"].as_i64().unwrap()).collect();
    lengths.sort();
    assert_eq!(lengths, vec![5, 40_000, 70_001], "{lang}: file lengths");
    assert!(files.iter().all(|f| f["progress"].as_f64() == Some(1.0)), "{lang}: file progress");
    assert!(empty(get("peers")), "{lang}: an isolated session has peers");
    assert!(empty(get("trackers")), "{lang}: a trackerless torrent has trackers");
    let limits = get("share_limits");
    assert!(nothing(limits, "ratio") && nothing(limits, "seed_minutes"), "{lang}: share_limits {limits}");
    assert!(
        get("magnet_uri").as_str().unwrap().starts_with(&format!("magnet:?xt=urn:btih:{hash}&dn=Alpha")),
        "{lang}: magnet_uri"
    );
    // The web interface is off, so there is nothing to stream from.
    eq("stream_url", json!(""));
    eq("dht_nodes", json!(0));
    assert!(get("listen_port").as_u64().is_some(), "{lang}: listen_port");
    let rates = get("session_rates");
    assert!(rates["download"].is_number() && rates["upload"].is_number(), "{lang}: session_rates {rates}");
    assert!(empty(get("labels")), "{lang}: labels");
    assert!(get("free_space").as_u64().unwrap() > 0, "{lang}: free_space");
    // Seven pieces of 16 KiB: one column each, however many were asked for.
    let map = get("piece_map");
    assert_eq!(map["have"], json!(vec![255; 7]), "{lang}: piece_map of a complete torrent");
    assert_eq!(map["inflight"], json!(vec![0; 7]), "{lang}: piece_map of a torrent fetching nothing");
    let speed = get("speed_limits");
    for k in ["download", "upload", "alt_download", "alt_upload"] {
        assert_eq!(speed[k], json!(0), "{lang}: speed_limits.{k} starts unlimited");
    }
    assert_eq!(speed["alt_speed"], json!(false));

    // ---- control ----
    eq("rename", json!(NONE));
    eq("torrent@renamed", json!("Renamed by a plugin"));
    eq("set_share_limits", json!(NONE));
    eq("share_limits@set", json!({ "ratio": 2.5, "seed_minutes": 90 }));
    eq("set_file_priority", json!(NONE));
    eq("files@priority", json!(2));
    eq("queue_move", json!(true));
    eq("queue_move@nonsense", json!(false));
    eq("pause", json!(NONE));
    eq("torrent@paused", json!(true));
    for k in ["resume", "reannounce"] {
        eq(k, json!(NONE));
    }

    // ---- labels ----
    let id = get("create_label").as_i64().expect("create_label returns an id");
    eq("create_label@again", json!(id));
    let feeds = get("create_label@feeds").as_i64().expect("a second label");
    assert_ne!(id, feeds, "{lang}: two labels, one id");
    let mut created: Vec<(i64, String)> = get("labels@created")
        .as_array()
        .unwrap()
        .iter()
        .map(|l| (l["id"].as_i64().unwrap(), l["name"].as_str().unwrap().to_owned()))
        .collect();
    created.sort();
    let mut want = vec![(id, String::from("Plugins")), (feeds, String::from("Feeds"))];
    want.sort();
    assert_eq!(created, want, "{lang}: labels after create_label");
    eq("set_label", json!(NONE));
    eq("torrent@labelled", json!("Plugins"));
    eq("clear_label", json!(NONE));
    eq("torrent@cleared", json!(""));
    eq("delete_label", json!(NONE));
    eq("labels@deleted", json!([{ "id": feeds, "name": "Feeds" }]));

    // ---- speed ----
    for k in ["set_speed_limits", "set_alt_speed_limits", "set_alt_speed"] {
        eq(k, json!(NONE));
    }
    let speed = get("speed_limits@set");
    assert_eq!(
        (&speed["download"], &speed["upload"], &speed["alt_download"], &speed["alt_upload"]),
        (&json!(100), &json!(50), &json!(10), &json!(5)),
        "{lang}: speed_limits after setting them"
    );
    assert_eq!(speed["alt_speed"], json!(true));
    assert_eq!(speed["alt_active"], json!(true), "{lang}: the switch is on, so the limits are in force");

    // ---- data ----
    eq("data_set", json!(true));
    eq("data_get", json!("blue"));
    eq("data_keys", json!(["colour"]));
    eq("data_remove", json!(NONE));
    eq("data_get@removed", json!(NONE));

    // ---- network ----
    let got = get("http_get");
    assert_eq!(
        (&got["ok"], &got["status"], &got["body"]),
        (&json!(true), &json!(200), &json!("hello from the server")),
        "{lang}: http_get {got}"
    );
    let refused = get("http_get@file");
    assert_eq!(refused["ok"], json!(false));
    assert!(refused["error"].as_str().unwrap().contains("http"), "{lang}: {refused}");
    let got = get("http_request");
    assert_eq!(
        (&got["ok"], &got["status"], &got["body"], &got["headers"]["content-length"]),
        (&json!(true), &json!(200), &json!("hello from the server"), &json!("21")),
        "{lang}: http_request {got}"
    );
    eq("resolve_magnet", json!(NONE));

    // ---- add ----
    eq("add_magnet", json!(true));
    eq("add_torrent_file", json!(true));
    eq("add_torrent_file@garbage", json!(false));
    eq("add_torrent_url", json!(true));

    // ---- execute and notify: refused before they do anything ----
    eq("run", json!(true));
    eq("run@missing", json!(false));
    for (k, why) in [("open", "open: argument 1 must be a string"), ("notify", "notify: argument 1 must be a string")] {
        let said = get(k).as_str().unwrap();
        assert!(said.contains(why), "{lang}: {k} said {said:?}");
    }

    // ---- ui: each call answers nothing; what they did is checked below ----
    for k in [
        "ui_window", "ui_status", "ui_input", "ui_buttons", "ui_rows", "ui_groups", "ui_file_menu",
        "ui_menu", "ui_form", "ui_form_close", "ui_form@again", "ui_configurable", "ui_show",
        "ui_torrent_menu", "ui_status_bar", "ui_details_tab", "ui_details", "ui_column",
        "ui_column_values", "search_engine",
    ] {
        eq(k, json!(NONE));
    }
    let said = get("ui_column_values@wrong");
    assert!(said.as_str().unwrap().contains("a map of info hash to text"), "{lang}: ui_column_values said {said}");
    eq("search_results@outside", json!(false));
}

/// The surfaces the plugin declared, as the window would draw them.
fn check_ui(name: &str) {
    let ui = super::ui::snapshot(name).expect("the plugin declared no surfaces");
    assert_eq!(ui.icon, "M0 0h24v24H0z");
    assert_eq!(ui.title, "Every function");
    assert_eq!(ui.status, "All here");
    assert_eq!(ui.placeholder, "Type here");
    assert_eq!(ui.buttons, vec![(String::from("go"), String::from("Go"))]);
    assert_eq!(ui.rows.len(), 1);
    let row = &ui.rows[0];
    assert_eq!((row.id.as_str(), row.title.as_str(), row.subtitle.as_str(), row.selected), ("1", "One", "first", true));
    assert_eq!(ui.groups.len(), 1);
    assert_eq!(ui.groups[0].title, "Group");
    assert_eq!(ui.file_menu, vec![(String::from("play"), String::from("Play"))]);
    assert_eq!(ui.menu_title, "Tools");
    assert_eq!(ui.menu_items.len(), 2);
    assert_eq!((ui.form_id.as_str(), ui.form_title.as_str()), ("cfg", "Settings"));
    assert_eq!(ui.fields.len(), 1);
    let field = &ui.fields[0];
    assert_eq!((field.id.as_str(), field.kind.as_str(), field.value.as_str()), ("mode", "choice", "b"));
    assert_eq!(field.options, vec!["a", "b"]);
    assert!(ui.configurable);
    assert_eq!(ui.torrent_menu, vec![(String::from("send"), String::from("Send"))]);
    assert_eq!(ui.status_bar, "Ready now", "a status-bar line is one line");
    assert_eq!(ui.details_title, "Every");
    assert_eq!(ui.details_rows, vec![(String::from("Pieces"), String::from("7"))]);
    assert_eq!(ui.column_title, "Every");
    assert_eq!(ui.column_values.values().collect::<Vec<_>>(), vec!["seen"]);
    let engine = super::search::engines().into_iter().find(|e| e.plugin == name).expect("no search engine");
    assert_eq!(engine.title, "Every engine");
    assert_eq!(engine.categories, vec!["all", "movies", "tv"], "unknown categories are dropped");
}

/// Wait until the torrent is back in the engine under a new id: the
/// forget-and-re-add an operation started has finished, rather than not yet
/// begun - before then the old torrent still looks seeding.
fn readded(session: &crate::bittorrent::session::Session, hash: &str, before: Option<usize>, what: &str) {
    until(&format!("{what} to re-add the torrent"), || {
        session.engine_id(hash).filter(|now| Some(*now) != before).map(|_| ())
    });
}

/// Poll until `found` answers, or fail naming what never happened.
fn until<T>(what: &str, found: impl Fn() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(v) = found() {
            return v;
        }
        assert!(start.elapsed() < PATIENCE, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn base64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// A server on the loopback address answering GETs for these paths, and 404
/// for anything else, until the test ends. Returns its base URL.
pub(super) fn serve(routes: Vec<(&'static str, Vec<u8>)>) -> String {
    crate::core::geoip::serve_http(routes.into_iter().map(|(path, body)| (path, 200, body)).collect()).0
}
