//! The web remote's page itself, in a real browser.
//!
//! `endpoint_tests` proves every route answers; nothing there runs the page's
//! script. This loads `index.html` from a real listener into headless Firefox,
//! logs in, and drives it the way a person does - the row, the toolbar, the
//! details dialog's tabs, the add dialog with its folder browser, the trash
//! button's question, the preferences drawer - then checks each write against
//! the session or its `Configuration`, not just against what the page shows.
//!
//! Firefox is driven over Marionette, its own automation protocol: plain TCP,
//! `<length>:<json>` frames, so no driver binary and no crate. Only the handful
//! of commands this needs are spoken.
//!
//! Ignored by default: it needs Firefox, and skips with a message where there
//! is none. `FIREFOX=/path/to/firefox` picks one that is not on the PATH. Run:
//!
//! ```text
//! cargo test --bin nanotorrent-gui page_tests -- --ignored
//! ```
//!
//! Isolated like the endpoint tests: the session talks to nobody, the browser
//! gets a fresh profile under the temp directory, runs headless, and every
//! request it might make beyond loopback is pointed at a proxy on the discard
//! port. Screenshots land in `images/tests/web-*.png`, beside the desktop's.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{Value, json};

use super::auth::{Attempts, Credentials, Limits};
use super::{AppState, file_rows, make_app};
use crate::bittorrent::session::live_tests::{Live, folder, make, slow_peer};
use crate::bittorrent::torrent_create::TorrentVersion;
use crate::core::configuration::Configuration;
use crate::core::environment::Environment;

/// Generous for the same reason `live_tests` is: a debug build on a loaded
/// machine. A pass waits a small fraction of this for anything.
const PATIENCE: Duration = Duration::from_secs(30);

/// The key Marionette marks an element reference with (WebDriver's own).
const ELEMENT: &str = "element-6066-11e4-a52e-4f735466cecf";

/// Poll `done` until it holds, or fail naming what was being waited for.
fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < PATIENCE, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `$FIREFOX`, else the first `firefox` on the PATH, else where the
/// installers put it.
fn find_firefox() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("FIREFOX") {
        return Some(PathBuf::from(p));
    }
    let exe = if cfg!(windows) { "firefox.exe" } else { "firefox" };
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join(exe))
        .chain([
            PathBuf::from(r"C:\Program Files\Mozilla Firefox\firefox.exe"),
            PathBuf::from("/Applications/Firefox.app/Contents/MacOS/firefox"),
        ])
        .find(|p| p.is_file())
}

/// Preferences for a browser that shows nothing, asks nothing and talks to
/// nobody but the server under test.
///
/// The proxy is the backstop: anything not switched off by name still goes to
/// the discard port and dies there. Loopback is never proxied, which is what
/// lets the page through.
const USER_JS: &[(&str, &str)] = &[
    // 0: pick a free port and write it to MarionetteActivePort in the profile.
    ("marionette.port", "0"),
    ("network.proxy.type", "1"),
    ("network.proxy.http", "\"127.0.0.1\""),
    ("network.proxy.http_port", "9"),
    ("network.proxy.ssl", "\"127.0.0.1\""),
    ("network.proxy.ssl_port", "9"),
    ("network.proxy.allow_hijacking_localhost", "false"),
    ("network.trr.mode", "5"),
    ("network.dns.disablePrefetch", "true"),
    ("network.prefetch-next", "false"),
    ("network.http.speculative-parallel-limit", "0"),
    ("network.captive-portal-service.enabled", "false"),
    ("network.connectivity-service.enabled", "false"),
    ("dom.push.connection.enabled", "false"),
    ("services.settings.server", "\"data:,#remote-settings-dummy/v1\""),
    ("app.update.disabledForTesting", "true"),
    ("app.normandy.enabled", "false"),
    ("extensions.update.enabled", "false"),
    ("extensions.getAddons.cache.enabled", "false"),
    ("browser.safebrowsing.malware.enabled", "false"),
    ("browser.safebrowsing.phishing.enabled", "false"),
    ("browser.safebrowsing.downloads.enabled", "false"),
    ("browser.region.network.url", "\"\""),
    ("browser.shell.checkDefaultBrowser", "false"),
    ("browser.startup.homepage_override.mstone", "\"ignore\""),
    ("browser.startup.page", "0"),
    ("browser.aboutwelcome.enabled", "false"),
    ("datareporting.policy.dataSubmissionEnabled", "false"),
    ("datareporting.healthreport.uploadEnabled", "false"),
    ("toolkit.telemetry.enabled", "false"),
    ("toolkit.telemetry.reportingpolicy.firstRun", "false"),
    // `http://u:pw@host/` logs in without "You are about to log in as u".
    ("network.http.phishy-userpass-length", "255"),
];

/// A headless Firefox of our own, and a Marionette session in it. Dropping it
/// kills that process - by the PID we started, nothing else - and deletes its
/// profile.
struct Browser {
    child: Child,
    profile: PathBuf,
    conn: Option<BufReader<TcpStream>>,
    next: u64,
}

impl Browser {
    fn launch(exe: &Path) -> Browser {
        let profile = std::env::temp_dir().join(format!("nt-firefox-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&profile);
        std::fs::create_dir_all(&profile).unwrap();
        let prefs: String = USER_JS.iter().map(|(k, v)| format!("user_pref(\"{k}\", {v});\n")).collect();
        std::fs::write(profile.join("user.js"), prefs).unwrap();

        let child = Command::new(exe)
            .args(["--headless", "--marionette", "--no-remote", "--profile"])
            .arg(&profile)
            .env("MOZ_HEADLESS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("firefox did not start");
        // From here the guard owns the process, so a failure below still ends it.
        let mut b = Browser { child, profile, conn: None, next: 0 };

        let port_file = b.profile.join("MarionetteActivePort");
        let mut stream = None;
        until("Marionette to listen", || {
            stream = std::fs::read_to_string(&port_file)
                .ok()
                .and_then(|p| p.trim().parse::<u16>().ok())
                .and_then(|port| TcpStream::connect(("127.0.0.1", port)).ok());
            stream.is_some()
        });
        let stream = stream.unwrap();
        stream.set_read_timeout(Some(PATIENCE * 2)).unwrap();
        b.conn = Some(BufReader::new(stream));
        let hello = b.frame();
        assert_eq!(hello["marionetteProtocol"], 3, "{hello}");
        // Prompts are left open for the test to answer, not dismissed.
        b.run("WebDriver:NewSession", json!({ "unhandledPromptBehavior": "ignore" }));
        b
    }

    fn frame(&mut self) -> Value {
        let conn = self.conn.as_mut().unwrap();
        let mut len = Vec::new();
        conn.read_until(b':', &mut len).unwrap();
        len.pop();
        let len: usize = String::from_utf8_lossy(&len).parse().expect("a Marionette frame length");
        let mut body = vec![0; len];
        conn.read_exact(&mut body).unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// One command; its result, or the error Marionette gave.
    fn send(&mut self, name: &str, params: Value) -> Result<Value, Value> {
        self.next += 1;
        let body = json!([0, self.next, name, params]).to_string();
        let conn = self.conn.as_mut().unwrap().get_mut();
        conn.write_all(format!("{}:{body}", body.len()).as_bytes()).unwrap();
        loop {
            let reply = self.frame();
            if reply[0] == 1 && reply[1] == self.next {
                return if reply[2].is_null() { Ok(reply[3].clone()) } else { Err(reply[2].clone()) };
            }
        }
    }

    fn run(&mut self, name: &str, params: Value) -> Value {
        self.send(name, params).unwrap_or_else(|e| panic!("{name} failed: {e}"))
    }

    /// Run `script` in the page (a function body: `return` what you want).
    fn js(&mut self, script: &str) -> Value {
        self.run("WebDriver:ExecuteScript", json!({ "script": script, "args": [] }))["value"].take()
    }

    /// Wait until `expr`, a JavaScript expression, is truthy; its value.
    fn wait(&mut self, what: &str, expr: &str) -> Value {
        let script = format!("return ({expr}) || null;");
        let mut last = Value::Null;
        until(what, || {
            last = self.js(&script);
            !last.is_null() && last != json!(false) && last != json!(0) && last != json!("")
        });
        last
    }

    /// Wait for `expr` to be an element that is on screen and enabled; its
    /// reference. An option counts as on screen when its list box is: a
    /// closed one draws none of its options.
    fn element(&mut self, what: &str, expr: &str) -> Value {
        let found = self.wait(
            what,
            &format!(
                "(el => el && (el.closest('select') || el).getClientRects().length > 0 && !el.disabled && el)({expr})"
            ),
        );
        json!({ "id": found[ELEMENT] })
    }

    /// Click it - finding it again if the page redrew it in between, which the
    /// torrent list does every second.
    fn click(&mut self, what: &str, expr: &str) {
        loop {
            let el = self.element(what, expr);
            match self.send("WebDriver:ElementClick", el) {
                Err(e) if e["error"] == "stale element reference" => continue,
                Err(e) => panic!("clicking {what} failed: {e}"),
                Ok(_) => return,
            }
        }
    }

    /// Press it, hold for `held`, release: the way a person's click spans
    /// whatever the page does meanwhile, which a synthetic click never does.
    fn press(&mut self, what: &str, expr: &str, held: Duration) {
        let el = self.element(what, expr);
        let steps = json!([
            { "type": "pointerMove", "origin": { ELEMENT: el["id"] }, "x": 0, "y": 0 },
            { "type": "pointerDown", "button": 0 },
            { "type": "pause", "duration": held.as_millis() as u64 },
            { "type": "pointerUp", "button": 0 },
        ]);
        let mouse = json!({ "type": "pointer", "id": "mouse", "parameters": { "pointerType": "mouse" }, "actions": steps });
        self.run("WebDriver:PerformActions", json!({ "actions": [mouse] }));
        self.run("WebDriver:ReleaseActions", json!({}));
    }

    /// Clear a text box and type into it, keystroke by keystroke.
    fn type_into(&mut self, what: &str, expr: &str, text: &str) {
        let el = self.element(what, expr);
        let _ = self.send("WebDriver:ElementClear", el.clone());
        let mut params = el;
        params["text"] = json!(text);
        self.run("WebDriver:ElementSendKeys", params);
    }

    /// Answer the open `prompt()` or `confirm()`, typing `text` first if given.
    fn answer_prompt(&mut self, what: &str, text: Option<&str>) {
        until(what, || self.send("WebDriver:GetAlertText", json!({})).is_ok());
        if let Some(text) = text {
            self.run("WebDriver:SendAlertText", json!({ "text": text }));
        }
        self.run("WebDriver:AcceptAlert", json!({}));
    }

    fn screenshot(&mut self, name: &str) {
        let png = self.run("WebDriver:TakeScreenshot", json!({ "full": false }));
        let bytes = base64::engine::general_purpose::STANDARD.decode(png["value"].as_str().unwrap()).unwrap();
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("images/tests");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("web-{name}.png")), bytes).unwrap();
    }

    /// Wait for the page to have run its script to the end, then start
    /// recording what goes wrong in it.
    ///
    /// The last statements of the script build the pager and wire the column
    /// headers, so their output is the proof that nothing threw on the way
    /// there - an error during load is otherwise invisible, since nothing is
    /// listening yet. After that: uncaught errors, unhandled rejections, CSP
    /// refusals, and every toast, which is how the page reports a failed call.
    fn loaded(&mut self) {
        self.wait(
            "the page's script to run to the end",
            "document.querySelector('#page-size option') && document.querySelector('#head th.sortable')
             && document.getElementById('link').classList.contains('ok')",
        );
        self.js(
            "if (window.__nt) return;
             const nt = window.__nt = { errors: [], toasts: [] };
             addEventListener('error', (e) => nt.errors.push(`${e.message} at ${e.filename}:${e.lineno}`));
             addEventListener('unhandledrejection', (e) =>
               nt.errors.push('unhandled rejection: ' + ((e.reason && e.reason.message) || e.reason)));
             document.addEventListener('securitypolicyviolation', (e) =>
               nt.errors.push(`CSP refused ${e.blockedURI} (${e.violatedDirective})`));
             new MutationObserver((changes) => {
               for (const c of changes) for (const n of c.addedNodes) nt.toasts.push([n.className, n.textContent]);
             }).observe(document.getElementById('toasts'), { childList: true });",
        );
    }

    /// Nothing has gone wrong in this page so far: no script error and no
    /// toast but the informational kind. No text a person would read as
    /// broken - a template left unfilled, or a value the script never had.
    /// And nothing the script hid still drawn: `hidden` is only the browser's
    /// own `display: none`, which any `display` in the stylesheet overrides.
    fn healthy(&mut self, when: &str) {
        let shown = self.js(
            "return [...document.querySelectorAll('[hidden]')]
               .filter(e => getComputedStyle(e).display !== 'none').map(e => e.id || e.className)",
        );
        assert_eq!(shown, json!([]), "hidden, but drawn anyway, {when}");
        let seen = self.js("return window.__nt");
        assert_eq!(seen["errors"], json!([]), "script errors {when}");
        let bad: Vec<_> = seen["toasts"].as_array().unwrap().iter().filter(|t| t[0] != "toast info").collect();
        assert!(bad.is_empty(), "error toasts {when}: {bad:?}");
        let text = self.js("return document.body.innerText").as_str().unwrap().to_owned();
        for junk in ["undefined", "NaN", "[object", "{{", "{0}"] {
            assert!(!text.contains(junk), "{junk:?} on screen {when}:\n{text}");
        }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        // A failed step is easier to read with what the page saw and showed.
        if std::thread::panicking() && self.conn.is_some() {
            let script = json!({ "script": "return [window.__nt, document.body.innerText]", "args": [] });
            if let Ok(seen) = self.send("WebDriver:ExecuteScript", script) {
                eprintln!("the page at the failure: {}", seen["value"]);
            }
            self.screenshot("failure");
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        // Its content processes go with it, a moment later; give their files
        // a few tries before giving up on the folder.
        for _ in 0..20 {
            if std::fs::remove_dir_all(&self.profile).is_ok() || !self.profile.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// The real app on a real listener, on a port the system picked.
struct Server {
    port: u16,
    handle: actix_web::dev::ServerHandle,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    fn start(state: actix_web::web::Data<AppState>, password: &str) -> Server {
        use actix_web::web::Data;
        let creds = Data::new(Credentials {
            username: "u".into(),
            password_hash: Credentials::hash_password(password).unwrap(),
        });
        let attempts = Data::new(Attempts::new(Limits::default()));
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            actix_web::rt::System::new().block_on(async move {
                let server = actix_web::HttpServer::new(move || {
                    make_app(state.clone(), creds.clone(), attempts.clone(), None, 1 << 20)
                })
                .workers(2)
                .shutdown_timeout(1)
                .disable_signals()
                .bind("127.0.0.1:0")
                .unwrap();
                let port = server.addrs()[0].port();
                let server = server.run();
                tx.send((port, server.handle())).unwrap();
                let _ = server.await;
            });
        });
        let (port, handle) = rx.recv().expect("the web server did not start");
        Server { port, handle, thread: Some(thread) }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // Not graceful: an open event stream never finishes on its own.
        actix_web::rt::System::new().block_on(self.handle.stop(false));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A row's element in the torrent list, as a JavaScript expression.
fn row(hash: &str) -> String {
    format!("document.querySelector('#rows tr[data-hash=\"{hash}\"]')")
}

/// The page, as a person uses it, over a real session: every control that
/// writes is checked against the session or the configuration, and the page
/// must get through all of it without a script error, a CSP refusal or an
/// error toast.
///
/// Pinned, in the order a person meets them: the seeded torrent's row with
/// its name, size and state; pause from the row - pressed for longer than the
/// list takes to redraw - and resume from the toolbar;
/// the details dialog - a file's priority, a tracker added and removed (the
/// removal through its confirmation), a tag added and taken off, the ratio
/// and seed-time limits, each limit leaving the other alone; rename through
/// the browser's own prompts; the add dialog, with the .torrent inspected, a
/// file unticked and the folder chosen in the folder browser; removal through
/// the trash button's question; the turtle both ways; the plugins and search
/// panels; the theme picker; and the preferences drawer, whose Save writes
/// three kinds of control and reloads the page in the language just chosen.
#[test]
#[ignore = "needs Firefox; run with --ignored"]
fn the_web_page_works_in_a_real_browser() {
    let Some(firefox) = find_firefox() else {
        eprintln!("page_tests: no Firefox found (set FIREFOX to its path); skipped");
        return;
    };
    let started = Instant::now();

    let live = Live::start("webpage");
    let source = folder(&live.data().join("set"));
    // Through a tracker, to a slow downloader, so the Peers tab has a real peer.
    let (hash, _tracker, _peer) = slow_peer("webpage-peer", &live, &source);
    let other = folder(&live.root.join("other"));
    std::fs::write(other.join("marker"), b"different content, different hash").unwrap();
    let other_torrent = live.root.join("other.torrent");
    std::fs::write(&other_torrent, make(&other, TorrentVersion::V1)).unwrap();
    let incoming = live.data().join("incoming");
    std::fs::create_dir_all(&incoming).unwrap();

    let session = live.session.clone().unwrap();
    let state = actix_web::web::Data::new(AppState {
        errors: Arc::new(std::sync::Mutex::new(session.subscribe())),
        session: session.clone(),
        cfg: Arc::new(Configuration::new(live.db.clone())),
        env: Arc::new(Environment::at(live.root.join("profile"))),
        stream_tokens: Arc::default(),
        geoip: crate::core::geoip::GeoIp::new(),
    });
    let cfg = state.cfg.clone();
    let tr = state.translator();
    // Declared before the browser so it is dropped after it: the browser's
    // event stream goes first, then the server, then the session.
    let server = Server::start(state.clone(), "pw");
    let mut b = Browser::launch(&firefox);
    b.run("WebDriver:SetWindowRect", json!({ "width": 1600, "height": 1000 }));

    let paused = |want: bool| {
        let s = session.clone();
        let h = hash.clone();
        move || s.torrent(&h).is_some_and(|t| t.paused == want)
    };

    // --- logging in and the first paint ---------------------------------
    // Credentials in the URL once, to fill the browser's login cache, then the
    // plain address - which is where a person is after answering the browser's
    // login box. Not the page itself at `u:pw@`: a page loaded from there
    // resolves every relative fetch() to a URL with credentials in it, which
    // the browser refuses, so every button fails.
    let home = format!("http://127.0.0.1:{}/", server.port);
    b.run("WebDriver:Navigate", json!({ "url": format!("http://u:pw@127.0.0.1:{}/api/session", server.port) }));
    b.run("WebDriver:Navigate", json!({ "url": home }));
    b.loaded();
    let r = row(&hash);
    let cells = b.wait(
        "the seeded torrent's row",
        &format!(
            "(r => r && [r.querySelector('td.name').textContent, r.querySelector('td[data-col=\"1\"]').textContent,
                        r.querySelector('td[data-col=\"3\"] .state').textContent])({r})"
        ),
    );
    assert_eq!(cells, json!(["set", "1.02 MB", tr.i18n("state_uploading")]));
    assert_eq!(b.js("return document.getElementById('version').textContent"), format!("v{}", env!("CARGO_PKG_VERSION")));
    assert_eq!(b.js("return document.getElementById('count').textContent"), tr.i18n("num_torrents").replace("{0}", "1"));
    b.healthy("after the first paint");
    b.screenshot("list");

    // --- pause from the row, resume from the toolbar ---------------------
    let state_text = format!("{r}.querySelector('td[data-col=\"3\"] .state').textContent");
    // Held across a redraw: the list is rebuilt every second, and a press
    // that straddled one used to lose its click.
    b.press("the row's pause button", &format!("{r}.querySelector('.actions button:nth-child(1)')"), Duration::from_millis(1500));
    until("the pause to reach the session", paused(true));
    b.wait("the row to say so", &format!("{state_text} === {}", json!(tr.i18n("state_uploading_paused"))));
    b.click("the row", &format!("{r}.querySelector('td.name')"));
    b.wait("the selection", &format!("{r}.classList.contains('sel')"));
    b.click("the toolbar's resume", "document.getElementById('tb-resume')");
    until("the resume to reach the session", paused(false));
    b.wait("the row to say so", &format!("{state_text} === {}", json!(tr.i18n("state_uploading"))));

    // --- details: files ---------------------------------------------------
    b.click("the row's details button", &format!("{r}.querySelector('.actions button:nth-child(4)')"));
    b.wait("the details dialog", "document.getElementById('tdet').open");
    let files = b.wait(
        "the file tree",
        "(l => l.length === 4 && l)([...document.querySelectorAll('#tdet-files .lrow')].map(e => e.textContent))",
    );
    assert!(files.to_string().contains("sub"), "a folder row for sub/: {files}");
    b.screenshot("details");
    let a = file_rows(&session, &hash).into_iter().find(|f| f.name.ends_with("a.bin")).unwrap().index;
    let a_row = "[...document.querySelectorAll('#tdet-files .lrow')].find(e => e.querySelector('.grow').textContent === 'a.bin')";
    b.click("a.bin's High priority", &format!("{a_row}.querySelector('select option[value=\"2\"]')"));
    until("the priority to reach the session", || {
        file_rows(&session, &hash).iter().any(|f| f.index == a && f.priority == 2)
    });

    // --- details: peers ---------------------------------------------------
    // The slow downloader, with every column filled in: its address, client,
    // connection, how far it is, and what it has had from us - refreshed by
    // the tab while it is open, so the row is waited for, not read once.
    b.click("the Peers tab", "document.querySelector('#tdet-tabs [data-pane=\"tdet-p-peers\"]')");
    let heads = b.wait(
        "the peer table's captions",
        "(h => h.length === 7 && h)([...document.querySelectorAll('#tdet-peers th')].map(e => e.textContent))",
    );
    assert!(heads.to_string().contains(&tr.i18n("peer_client")), "{heads}");
    let peer_row = b.wait(
        "the downloading peer's row",
        "[...document.querySelectorAll('#tdet-peers tr')].map(r => [...r.querySelectorAll('td')].map(d => d.textContent))\
         .find(c => c.length === 7 && c[0].startsWith('127.0.0.1:') && c[2] && c[3] === 'TCP'\
           && /^\\d+\\.\\d%$/.test(c[4]) && c[4] !== '100.0%' && c[6] !== '0 B')",
    );
    assert!(peer_row.to_string().contains("127.0.0.1:"), "{peer_row}");
    b.screenshot("details-peers");

    // --- details: trackers ------------------------------------------------
    // A tracker change makes the engine forget the torrent and add it back,
    // and until it is back every call on its hash is a 404. So each step waits
    // for the new engine id as well as for the tracker - see `readd` in
    // `endpoint_tests`.
    let tracker = "http://127.0.0.1:9/announce";
    let trackers = || {
        session.tracker_rows(&hash, &tr).into_iter().map(|row| row.label.trim().to_owned()).collect::<Vec<_>>()
    };
    let readded = |before: Option<usize>| session.engine_id(&hash).is_some_and(|id| Some(id) != before);
    b.click("the Trackers tab", "document.querySelector('#tdet-tabs [data-pane=\"tdet-p-trackers\"]')");
    b.type_into("the tracker box", "document.getElementById('tdet-turl')", tracker);
    let before = session.engine_id(&hash);
    b.click("Add tracker", "document.getElementById('tdet-tadd')");
    until("the tracker to reach the session", || readded(before) && trackers().iter().any(|t| t == tracker));
    let tracker_row = format!(
        "[...document.querySelectorAll('#tdet-trackers .lrow')].find(e => e.querySelector('.grow').textContent.trim() === '{tracker}')"
    );
    let before = session.engine_id(&hash);
    b.click("the tracker's Remove", &format!("{tracker_row}?.querySelector('button.danger')"));
    b.click("Yes in the confirmation", "document.getElementById('ask').open && document.getElementById('ask-first')");
    until("the tracker to leave the session", || readded(before) && !trackers().iter().any(|t| t == tracker));
    b.wait("the tracker to leave the list", &format!("!{tracker_row}"));

    // --- details: tags ----------------------------------------------------
    let tags = || cfg.tags_for(&hash).into_iter().map(|t| t.name).collect::<Vec<_>>();
    b.click("the Tags tab", "document.querySelector('#tdet-tabs [data-pane=\"tdet-p-tags\"]')");
    b.type_into("the tag box", "document.getElementById('tdet-newtag')", "films");
    b.click("Add tag", "document.getElementById('tdet-tagadd')");
    until("the tag to reach the torrent", || tags() == ["films"]);
    b.click("the tag's tick", "document.querySelector('#tdet-tags input[data-tag=\"films\"]:checked')");
    until("the tag to come off", || tags().is_empty());

    // --- details: share limits --------------------------------------------
    b.click("the Share limits tab", "document.querySelector('#tdet-tabs [data-pane=\"tdet-p-limits\"]')");
    b.click("ratio 2", "document.querySelector('#tdet-ratio option[value=\"2\"]')");
    until("the ratio limit", || session.share_overrides(&hash) == (Some(2.0), None));
    b.click("1h of seeding", "document.querySelector('#tdet-seed option[value=\"60\"]')");
    until("the seed time limit, with the ratio kept", || session.share_overrides(&hash) == (Some(2.0), Some(60)));
    b.click("Force reannounce", "document.getElementById('tdet-reannounce')");
    b.screenshot("details-limits");
    b.healthy("after the details dialog");
    b.click("Close", "document.querySelector('#tdet button[value=\"close\"]')");
    b.wait("the details dialog to close", "!document.getElementById('tdet').open");

    // --- rename, through the browser's own prompt and confirm -------------
    b.click("the row's rename button", &format!("{r}.querySelector('.actions button:nth-child(3)')"));
    b.answer_prompt("the new-name prompt", Some("renamed"));
    b.answer_prompt("the rename-the-folder-too question", None);
    until("the new name in the session", || session.torrent(&hash).is_some_and(|t| t.name == "renamed"));
    assert!(live.data().join("renamed/a.bin").exists(), "the folder on disk follows the name");
    b.wait("the new name in the row", &format!("{r}.querySelector('td.name').textContent === 'renamed'"));

    // --- add: inspect, untick a file, pick the folder ----------------------
    b.click("Add torrent", "document.getElementById('btn-add')");
    b.wait("the add dialog", "document.getElementById('add').open");
    let picker = b.element("the file picker", "document.getElementById('add-file')");
    let mut keys = picker;
    keys["text"] = json!(other_torrent.to_string_lossy());
    b.run("WebDriver:ElementSendKeys", keys);
    b.wait(
        "the torrent to be inspected",
        "!document.getElementById('add-inspect').hidden && document.querySelectorAll('#add-files .f-item:not(.f-dir)').length === 4",
    );
    let marker = "[...document.querySelectorAll('#add-files .f-item')].find(e => e.querySelector('.f-name').textContent === 'marker')";
    b.click("marker's tick", &format!("{marker}.querySelector('input[type=checkbox]')"));
    b.wait("the count to drop", "document.getElementById('add-fhead').textContent.includes('3/4')");
    // Typed first so the browser opens there: with the box empty it opens at
    // the OS's Downloads folder, which is the real user's.
    b.type_into("the save path", "document.getElementById('add-path')", &live.data().to_string_lossy());
    b.click("Browse", "document.getElementById('add-browse')");
    b.click(
        "the incoming folder",
        "document.getElementById('browser').open && [...document.querySelectorAll('#browser-list button')].find(e => e.textContent.trim().endsWith('incoming'))",
    );
    b.wait("the browser to enter it", "document.getElementById('browser-path').textContent.endsWith('incoming')");
    b.click("Use this folder", "document.getElementById('browser-pick')");
    let picked = b.wait("the save path", "document.getElementById('add-path').value");
    assert_eq!(Path::new(picked.as_str().unwrap()), incoming);
    b.screenshot("add");
    b.healthy("in the add dialog");
    b.click("Add", "document.getElementById('add-ok')");
    until("the second torrent", || session.torrents(&Default::default()).len() == 2);
    let second = session.torrents(&Default::default()).into_iter().find(|t| t.info_hash != hash).unwrap();
    assert!(Path::new(&second.save_path).starts_with(&incoming), "saved under the folder picked: {}", second.save_path);
    let unticked: Vec<_> = file_rows(&session, &second.info_hash).into_iter().filter(|f| f.priority == 0).map(|f| f.name).collect();
    assert_eq!(unticked, ["marker"], "only the unticked file is skipped");
    let r2 = row(&second.info_hash);
    b.wait("its row", &r2);
    b.wait("the info toast", "window.__nt.toasts.some(t => t[0] === 'toast info')");

    // --- remove, through the trash button's question ---------------------
    b.click("the second row's trash button", &format!("{r2}.querySelector('.actions button:nth-child(5)')"));
    b.wait("the question", "document.getElementById('ask').open");
    b.screenshot("remove");
    b.click("Remove torrent", "document.getElementById('ask-first')");
    until("the removal", || session.torrents(&Default::default()).len() == 1);
    b.wait("its row to go", &format!("!{r2}"));

    // --- the turtle --------------------------------------------------------
    b.click("the turtle", "document.getElementById('tb-alt')");
    until("the alternative limits on", || cfg.get_bool("speed.alt_enabled"));
    b.wait("the turtle to light", "document.getElementById('tb-alt').classList.contains('on')");
    b.click("the turtle", "document.getElementById('tb-alt')");
    until("the alternative limits off", || !cfg.get_bool("speed.alt_enabled"));
    b.wait("the turtle to go dark", "!document.getElementById('tb-alt').classList.contains('on')");

    // --- plugins and search -------------------------------------------------
    b.click("the plugins button", "document.getElementById('btn-plugins')");
    b.wait("the plugin list", "document.getElementById('plugs').open && document.getElementById('plugs-list').textContent");
    b.click("Close", "document.querySelector('#plugs button[value=\"cancel\"]')");
    b.wait("the plugin list to close", "!document.getElementById('plugs').open");
    // The button only shows with a search plugin installed and this profile
    // has none, so it is pressed the way its own handler would be.
    b.js("document.getElementById('btn-search').click()");
    let engines = b.wait(
        "the search panel",
        "document.getElementById('srch').open && document.getElementById('srch-cat').options.length === 9
         && document.getElementById('srch-eng').options.length",
    );
    assert_eq!(engines, 1, "no engines here but All; a search would go to the network");
    b.type_into("the search box", "document.getElementById('srch-q')", "ubuntu");
    b.click("Search", "document.getElementById('srch-go')");
    b.wait("the answer", "document.getElementById('srch-status').textContent");
    b.click("Close", "document.querySelector('#srch button[value=\"cancel\"]')");
    b.wait("the search panel to close", "!document.getElementById('srch').open");

    // --- theme ----------------------------------------------------------------
    b.click("the dark theme", "document.querySelector('#theme option[value=\"dark\"]')");
    b.wait("the dark palette", "document.documentElement.dataset.theme === 'dark'");
    b.screenshot("dark");
    b.click("the light theme", "document.querySelector('#theme option[value=\"light\"]')");
    b.wait("the light palette", "document.documentElement.dataset.theme === 'light'");
    b.healthy("before the preferences");

    // --- preferences: three kinds of control, saved, and the page reloaded -
    b.click("the hamburger", "document.getElementById('btn-prefs')");
    b.wait("the drawer", "document.getElementById('drawer').classList.contains('open')");
    b.click("speed in title", "document.querySelector('.pref[title=\"speed-in-title\"] .toggle')");
    b.type_into("the low-disk limit", "document.getElementById('pref-low-disk-limit')", "7");
    b.click("French", "document.querySelector('#pref-language option[value=\"fr-FR\"]')");
    b.wait("three changes to save", "document.getElementById('drawer-note').textContent.startsWith('3 ')");
    b.screenshot("preferences");
    b.healthy("in the preferences");
    // A toast sits over the drawer's foot until it times out, and takes the
    // click meant for Save - as it would a person's.
    b.wait("the toasts to clear", "!document.querySelector('#toasts .toast')");
    b.click("Save", "document.getElementById('drawer-save')");
    until("the settings to be written", || {
        cfg.get_bool("ui.speed_in_title")
            && cfg.get_int("pause_on_low_disk_space_limit") == Some(7)
            && cfg.get_string("locale_name").as_deref() == Some("fr-FR")
    });
    b.wait("the reload", "!window.__nt");
    b.loaded();
    let french = crate::load_translator(&state.env, &cfg);
    let add = b.wait("the page in French", "document.getElementById('btn-add').textContent");
    assert_eq!(add, french.i18n("add_torrent_s"));
    assert_ne!(add, tr.i18n("add_torrent_s"), "a language whose words differ");
    b.wait(
        "the row in French",
        &format!("{state_text} === {}", json!(french.i18n("state_uploading"))),
    );
    let title = b.wait("the speeds in the title", "document.title !== 'NanoTorrent' && document.title");
    assert!(title.as_str().unwrap().ends_with(" NanoTorrent"), "{title}");
    b.screenshot("french");
    b.healthy("after the reload in French");

    eprintln!("page_tests: passed in {:.1}s", started.elapsed().as_secs_f32());
}
