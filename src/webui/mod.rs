//! Optional HTTP interface to the session.
//!
//! Off by default. When enabled it is the *only* interface on Linux and macOS
//! until the cross-platform UI lands, and a remote control alongside the Win32
//! window elsewhere.
//!
//! # Why Actix rather than axum
//!
//! Not routing taste - the connection layer. `actix-http` enforces a
//! `client_request_timeout` by default (slowloris on the header phase) and
//! `actix-server` caps concurrent connections; `axum::serve` wires up neither,
//! and hyper's equivalents are opt-in and assembled by hand in your own accept
//! loop. Those protections live inside actix-http's dispatcher, which owns the
//! socket, codec and timers together, so they cannot be lifted out and bolted
//! onto hyper - it is an either/or, and this is the safer default.
//!
//! # Threading
//!
//! Actix wants its own `System` (current-thread runtimes per worker), and the
//! session already owns a multi-threaded tokio runtime. They do not merge, so
//! the server gets a dedicated thread.
//!
//! That matters for every handler: `Session`'s API is synchronous with
//! `Runtime::block_on` inside it, and calling that from any async runtime
//! thread panics. **Every** call into `Session` therefore goes through
//! `web::block`, which hands it to a blocking pool thread that is not inside a
//! runtime. Call `state.session` directly from a handler and it will panic at
//! the first request.

mod auth;
pub mod cli;
mod fs;
mod qbt;
pub mod streamtoken;
pub mod tls;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use actix_web::dev::ServerHandle;
use actix_web::error::{ErrorBadRequest, ErrorNotFound};
use actix_web::middleware::from_fn;
use actix_web::{App, HttpResponse, HttpServer, Responder, web};
use anyhow::{Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::bittorrent::session::{AddParams, AddTorrentSource, Session, SessionEvent};
use crate::bittorrent::torrentstatus::{State, TorrentStatus};
use crate::core::configuration::Configuration;
use crate::core::environment::Environment;

pub use auth::{Credentials, Limits};

/// How the listener is secured.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TlsMode {
    Off,
    SelfSigned,
    Custom { cert: PathBuf, key: PathBuf },
}

#[derive(Clone, Debug)]
pub struct WebConfig {
    pub enabled: bool,
    pub bind_address: String,
    pub port: u16,
    pub username: String,
    pub password_hash: String,
    pub tls: TlsMode,
    pub advanced: Limits,
    /// Also answer qBittorrent's Web API under `/api/v2` - see [`qbt`].
    pub qbittorrent_api: bool,
}

/// Request body ceiling, in megabytes.
///
/// Actix's default is 2 KB, which rejects any real `.torrent` upload - one with
/// thousands of files runs to a few MB once base64'd. Still a cap, because an
/// unbounded body is free memory for anyone holding the password.
const MAX_BODY_MB: usize = 8;

impl Limits {
    /// Read the lockout settings, clamping each into a range that still yields
    /// a working lockout.
    ///
    /// Out-of-range is clamped rather than rejected, and missing falls back to
    /// the default: this runs on the startup path, and no value typed into a
    /// preferences field should be able to stop the interface coming up.
    pub fn load(cfg: &Configuration) -> Limits {
        let d = Limits::default();
        let secs = |key: &str, lo: u64, hi: u64, fallback: Duration| -> Duration {
            cfg.get_int(key).map_or(fallback, |v| {
                Duration::from_secs((v.max(0) as u64).clamp(lo, hi))
            })
        };

        Limits {
            // Zero is meaningful: it switches the lockout off. Anything above
            // it is clamped to something a person could plausibly mean.
            max_failures: cfg
                .get_int("webui.auth_max_failures")
                .map_or(d.max_failures, |v| v.clamp(0, 1000) as u32),
            // At least a second of window - a zero window would count every
            // failure in its own window and never trip.
            window: secs("webui.auth_window", 1, 86400, d.window),
            // A week's ceiling. No "forever": a lockout the owner cannot wait
            // out is a way to lock yourself out of your own client.
            block: secs("webui.auth_block", 1, 604_800, d.block),
        }
    }
}

impl WebConfig {
    /// Read the `webui.*` settings, substituting a working default for
    /// anything missing or out of range.
    ///
    /// Every fallback here is the safe one: loopback rather than any-address,
    /// and TLS on rather than off. A corrupt or half-written setting must not
    /// be the thing that puts a plaintext listener on the LAN.
    pub fn load(cfg: &Configuration) -> WebConfig {
        let tls = match cfg.get_string("webui.tls_mode").unwrap_or_default().as_str() {
            "off" => TlsMode::Off,
            "custom" => TlsMode::Custom {
                cert: PathBuf::from(cfg.get_string("webui.tls_cert_path").unwrap_or_default()),
                key: PathBuf::from(cfg.get_string("webui.tls_key_path").unwrap_or_default()),
            },
            // Unknown values fall back to the secure option rather than to
            // plaintext - a typo in the setting must not silently downgrade.
            _ => TlsMode::SelfSigned,
        };

        WebConfig {
            enabled: cfg.get_bool("webui.enabled"),
            bind_address: cfg
                .get_string("webui.bind_address")
                .filter(|b| !b.is_empty())
                .unwrap_or_else(|| String::from("127.0.0.1")),
            port: cfg
                .get_int("webui.port")
                .filter(|p| (1..=65535).contains(p))
                .unwrap_or(8443) as u16,
            username: cfg
                .get_string("webui.username")
                .filter(|u| !u.is_empty())
                .unwrap_or_else(|| String::from("nanotorrent")),
            password_hash: cfg.get_string("webui.password_hash").unwrap_or_default(),
            tls,
            advanced: Limits::load(cfg),
            qbittorrent_api: cfg.get_bool("webui.qbittorrent_api"),
        }
    }

    /// The `host:port` string to bind the listener to.
    fn socket_addr(&self) -> String {
        format!("{}:{}", self.bind_address, self.port)
    }

    /// True when the listener would accept connections from beyond this machine.
    fn is_exposed(&self) -> bool {
        !matches!(self.bind_address.as_str(), "127.0.0.1" | "::1" | "localhost")
    }
}

struct AppState {
    session: Arc<Session>,
    cfg: Arc<Configuration>,
    /// Needed to apply settings to the running session, and to let a `lang/`
    /// folder next to the executable override the compiled-in translations.
    env: Arc<Environment>,
    /// This layer's own subscription to session events, so /errors no longer
    /// competes with the desktop window for them. Both used to drain one
    /// shared queue, which meant whichever polled first won and the other
    /// silently lost the error.
    errors: Arc<std::sync::Mutex<std::sync::mpsc::Receiver<SessionEvent>>>,
    /// Capability tokens for the streaming endpoint - the one way in that is
    /// not the web interface's password. See [`streamtoken`].
    stream_tokens: Arc<streamtoken::StreamTokens>,
    /// The window's GeoIP database, for peer countries in the qBittorrent
    /// API. Empty (every lookup `None`) while switched off or still loading.
    geoip: Arc<crate::core::geoip::GeoIp>,
}

impl AppState {
    /// The configured language, for the setting descriptions and the strings
    /// the page itself renders.
    fn translator(&self) -> crate::ui::translator::Translator {
        crate::load_translator(&self.env, &self.cfg)
    }
}

// --- wire types -------------------------------------------------------------
// Deliberately separate from TorrentStatus: the internal struct is free to be
// renamed and reshaped, and a client should not break when it is.

#[derive(Serialize)]
struct SessionInfo {
    version: &'static str,
    listen_port: Option<u16>,
    dht_nodes: Option<i64>,
    download_rate: i64,
    upload_rate: i64,
    torrents: usize,
    /// Browsers holding an event stream open, this one included.
    clients: usize,
    /// Whether the alternative speed limits are on, so the turtle in the
    /// toolbar comes back lit after a reload rather than resetting to off.
    alt_speed: bool,
    /// Preferences > "Show speed in title bar", which the page's tab title
    /// follows as the desktop window's does.
    speed_in_title: bool,
    /// Preferences > "Use different text colours for torrent states".
    state_colors: bool,
    /// The colours set per state ("seeding" -> "#4493f8"), and for "progress"
    /// and "selection"; one missing here keeps the page's built-in colour.
    state_color_overrides: HashMap<&'static str, String>,
    /// Preferences > "Outline the text on a selected row" / "Shadow under the
    /// text on a selected row".
    selected_text_outline: bool,
    selected_text_shadow: bool,
    /// What plugins put in the main view: items on the torrent menu, a line
    /// for the status bar, and a column. Sent every second with the rest,
    /// because all three change whenever a plugin says so.
    plugins: PluginMainDto,
}

#[derive(Serialize)]
struct PluginMainDto {
    /// As for the file menu.
    torrent_menu: Vec<crate::plugins::ui::MenuItem>,
    /// Every plugin's status text, joined. Empty when none has any.
    status: String,
    /// `null` while no plugin has a column. `title` is `null` too when
    /// several share it - the page names it then.
    column: Option<PluginColumnDto>,
    /// Whether the details dialog has a Plugins tab.
    details: bool,
    /// Whether some plugin offers a search engine, which is what shows the
    /// Search button.
    search: bool,
}

#[derive(Serialize)]
struct PluginColumnDto {
    title: Option<String>,
    values: std::collections::BTreeMap<String, String>,
}

fn plugin_main() -> PluginMainDto {
    use crate::plugins::ui;
    PluginMainDto {
        torrent_menu: ui::torrent_menu_items(),
        status: ui::status_bar_text(),
        column: ui::column().map(|(title, values)| PluginColumnDto { title, values }),
        details: !ui::details_sections("").is_empty(),
        search: !crate::plugins::search::engines().is_empty(),
    }
}

#[derive(Serialize)]
struct TorrentDto {
    info_hash: String,
    name: String,
    state: State,
    paused: bool,
    progress: f32,
    size: i64,
    remaining: i64,
    download_rate: i64,
    upload_rate: i64,
    /// Bytes this torrent has, and has sent, over its whole life - kept
    /// across restarts.
    downloaded: i64,
    uploaded: i64,
    peers: i64,
    peers_total: i64,
    seeds: i64,
    seeds_total: i64,
    ratio: f32,
    /// Seconds, or null when not transferring - a duration is not a number
    /// everyone agrees on, so say which unit this is.
    eta_seconds: Option<u64>,
    availability: f32,
    save_path: String,
    label: Option<String>,
    queue_position: i64,
    added_on: String,
    completed_on: Option<String>,
    error: Option<String>,
}

impl From<TorrentStatus> for TorrentDto {
    fn from(t: TorrentStatus) -> TorrentDto {
        TorrentDto {
            state: t.state,
            info_hash: t.info_hash,
            name: t.name,
            paused: t.paused,
            progress: t.progress,
            size: t.total_wanted,
            remaining: t.total_wanted_remaining,
            download_rate: t.download_payload_rate,
            upload_rate: t.upload_payload_rate,
            downloaded: t.all_time_download,
            uploaded: t.all_time_upload,
            peers: t.peers_current,
            peers_total: t.peers_total,
            seeds: t.seeds_current,
            seeds_total: t.seeds_total,
            ratio: t.ratio,
            eta_seconds: t.eta.map(|d| d.as_secs()),
            // The UI dashes this when negative; negative zero is not negative,
            // which is how "-0.00" reaches the screen. Normalise it here so the
            // wire format never carries a signed zero.
            availability: if t.availability <= 0.0 { 0.0 } else { t.availability },
            save_path: t.save_path,
            label: (!t.label_name.is_empty()).then_some(t.label_name),
            queue_position: t.queue_position,
            added_on: t.added_on.to_rfc3339(),
            completed_on: t.completed_on.map(|d| d.to_rfc3339()),
            error: (!t.error.is_empty()).then_some(t.error),
        }
    }
}

// --- handlers ---------------------------------------------------------------

/// Each `{{key}}` in the page: where it sits, braces included, and the key.
fn placeholders(html: &str) -> impl Iterator<Item = (std::ops::Range<usize>, &str)> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let start = at + html[at..].find("{{")?;
        let end = start + html[start..].find("}}")? + 2;
        at = end;
        Some((start..end, &html[start + 2..end - 2]))
    })
}

/// Every string key the page asks for, through either channel.
///
/// Shared with the test that checks they all resolve: if the test scanned
/// separately it could agree with itself while disagreeing with what actually
/// gets substituted, which is the one thing worth ruling out.
fn template_keys(html: &str) -> Vec<&str> {
    let mut keys = Vec::new();
    for (_, key) in placeholders(html) {
        if key != "__T__" && !keys.contains(&key) {
            keys.push(key);
        }
    }

    // The script also reaches for strings the markup never names, as
    // `T.some_key`. Those have to be in the table or they arrive as
    // `undefined` - which is exactly how the first version shipped a toast
    // reading "undefined: Failed to fetch". `T` is only ever the string
    // table in this file, so matching on it is unambiguous.
    let mut rest = html;
    while let Some(at) = rest.find("T.") {
        let tail = &rest[at + 2..];
        let len = tail
            .find(|c: char| !c.is_ascii_lowercase() && !c.is_ascii_digit() && c != '_')
            .unwrap_or(tail.len());
        let key = &tail[..len];
        if !key.is_empty() && !keys.contains(&key) {
            keys.push(key);
        }
        rest = &rest[at + 2 + len..];
    }
    keys
}

/// Fill the page's `{{key}}` placeholders from the configured language.
///
/// Substituted here rather than fetched by the page: a second round trip would
/// show English first and then repaint, and this costs one pass over a page
/// that is already in memory.
///
/// `{{__T__}}` is special - it becomes a JSON object of every key the page
/// asked for, which the script uses for the strings it builds at runtime.
/// Serialising it as JSON is what keeps an apostrophe in a French translation
/// from ending a JavaScript string literal.
fn render_page(tr: &crate::ui::translator::Translator) -> String {
    let html = include_str!("index.html");

    let keys = template_keys(html);

    let table: std::collections::BTreeMap<&str, String> =
        keys.iter().map(|k| (*k, tr.i18n(k))).collect();
    let json = serde_json::to_string(&table).unwrap_or_else(|_| String::from("{}"));
    // It goes inside a <script>, where `</script>` in a string still ends the
    // element - JSON escaping does not touch it. `\u003c` is the same text to
    // the script and nothing at all to the HTML parser. A translation that
    // carried the tag (a lang file beside the program is read over the
    // built-in one) would otherwise run as script with the user's login.
    let json = json.replace('<', "\\u003c");

    let mut out = String::with_capacity(html.len() + json.len() + 512);
    let mut done = 0;
    for (span, key) in placeholders(html) {
        out.push_str(&html[done..span.start]);
        done = span.end;
        if key == "__T__" {
            out.push_str(&json);
        } else {
            // Escaped: a translation is data, and one containing < or & would
            // otherwise change the shape of the page. Also turns ' into
            // &apos;, which HTML5 decodes like any other entity; no
            // placeholder sits inside the script, where it would not be.
            out.push_str(&quick_xml::escape::escape(tr.i18n(key)));
        }
    }
    out.push_str(&html[done..]);
    out
}

/// `GET /favicon.ico` - the application icon.
///
/// Browsers ask for this unprompted on every first load, so without it the
/// server answers its own page with a 404 in the console. The same PNG the
/// desktop window uses, so the tab matches the app.
async fn h_favicon() -> impl Responder {
    HttpResponse::Ok()
        .content_type("image/png")
        .insert_header(("Cache-Control", "public, max-age=86400"))
        .body(&include_bytes!("../../res/app-256.png")[..])
}

/// The web remote itself - one file, compiled in.
///
/// Embedded rather than served from disk for the same reason `lang/*.json` is:
/// a single executable with nothing beside it to lose, and no path to get
/// wrong on three platforms.
async fn h_index(state: web::Data<AppState>) -> impl Responder {
    HttpResponse::Ok()
        .content_type("text/html; charset=utf-8")
        // Everything is inline, so 'unsafe-inline' is unavoidable - but the
        // rest still matters: default-src 'self' blocks loading or exfiltrating
        // to any other origin, which is the half of XSS that hurts. The page
        // itself never innerHTMLs server data; torrent names are attacker-
        // controlled and go in via textContent.
        .insert_header((
            "Content-Security-Policy",
            "default-src 'self'; style-src 'self' 'unsafe-inline'; \
             script-src 'self' 'unsafe-inline'; img-src 'self' data:; \
             form-action 'none'; frame-ancestors 'none'; base-uri 'none'",
        ))
        .insert_header(("X-Content-Type-Options", "nosniff"))
        // The remote shows filesystem paths and torrent names; keep them out
        // of any Referer sent to a site someone clicks through to.
        .insert_header(("Referrer-Policy", "no-referrer"))
        .body(render_page(&state.translator()))
}

/// `GET /api/session` - version, listen port, DHT node count, current rates
/// and how many torrents there are.
async fn h_session(state: web::Data<AppState>) -> actix_web::Result<impl Responder> {
    let st = state.clone();
    // web::block, not a direct call: see the threading note at the top.
    let info = web::block(move || {
        session_info(&st, st.session.torrents(&HashMap::new()).len())
    })
    .await?;

    Ok(web::Json(info))
}

/// Browsers currently holding an event stream open.
///
/// One stream is one viewer, which makes this the honest count of who is
/// watching - better than counting requests, which cannot tell a browser that
/// is still there from one that closed its tab an hour ago.
///
/// A global rather than something threaded through AppState: the desktop
/// window wants to read it, and it has no handle on the web server - the
/// server is rebuilt whenever the web settings change, and this outlives that.
static WEB_CLIENTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// How many browsers are watching right now.
pub fn connected_clients() -> usize {
    WEB_CLIENTS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Counts one viewer for as long as it is alive.
///
/// A guard rather than a decrement at the end of the loop: the loop can end by
/// break, by the channel closing, or by the task being dropped when the server
/// restarts, and only a Drop covers all three. Getting this wrong leaks a
/// viewer that never disconnects, and the count only ever climbs.
struct Viewer;

impl Viewer {
    fn new() -> Self {
        WEB_CLIENTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Viewer
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        WEB_CLIENTS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// How often a connected browser is sent a fresh snapshot.
///
/// One second, matching the desktop window's own tick. Polling could not
/// afford this - every request re-ran Argon2 - but a stream authenticates once,
/// so the frequency is now a question of bandwidth rather than CPU, and a few
/// kilobytes of JSON a second over a LAN is nothing.
const EVENT_TICK: std::time::Duration = std::time::Duration::from_secs(1);

/// Everything the page redraws itself from, in one object.
///
/// Built on the blocking pool: every session call in here blocks, which is the
/// same reason the individual handlers use `web::block`.
fn snapshot(state: &AppState) -> serde_json::Value {
    let rows = torrent_rows(state);
    serde_json::json!({
        "session": session_info(state, rows.len()),
        "torrents": rows,
        "errors": drain_errors(state),
    })
}

/// What `/api/session` reports, and the `session` part of each snapshot.
fn session_info(state: &AppState, torrents: usize) -> SessionInfo {
    let (down, up) = state.session.session_rates();
    SessionInfo {
        version: crate::buildinfo::version(),
        listen_port: state.session.listen_port(),
        dht_nodes: state.session.dht_nodes(),
        download_rate: down,
        upload_rate: up,
        torrents,
        clients: connected_clients(),
        alt_speed: state.cfg.get_bool("speed.alt_enabled"),
        speed_in_title: state.cfg.get_bool("ui.speed_in_title"),
        state_colors: state.cfg.get_bool("ui.state_colors"),
        state_color_overrides: ["downloading", "seeding", "completed", "stopped", "checking", "error", "progress", "selection"]
            .into_iter()
            .filter_map(|n| {
                let v = state.cfg.get_string(&format!("ui.state_color.{n}"))?;
                let (r, g, b) = crate::cli::parse_color(&v)?;
                Some((n, format!("#{r:02x}{g:02x}{b:02x}")))
            })
            .collect(),
        selected_text_outline: state.cfg.get_bool("ui.selected_text_outline"),
        selected_text_shadow: state.cfg.get_bool("ui.selected_text_shadow"),
        plugins: plugin_main(),
    }
}

/// Every torrent as the API shows it, with its label's name filled in.
fn torrent_rows(state: &AppState) -> Vec<TorrentDto> {
    state
        .session
        .torrents(&state.session.label_names())
        .into_iter()
        .map(TorrentDto::from)
        .collect()
}

/// Drain this layer's error queue into sentences.
///
/// The translator is built only when there is something to say with it: this
/// runs on every poll and loading a locale is a file read.
fn drain_errors(state: &AppState) -> Vec<String> {
    let mut drained = Vec::new();
    if let Ok(rx) = state.errors.lock() {
        let mut tr = None;
        while let Ok(event) = rx.try_recv() {
            if let SessionEvent::Error(err) = event {
                let tr = tr.get_or_insert_with(|| state.translator());
                drained.push(err.text(tr));
            }
        }
    }
    drained
}

/// `GET /api/events` - a Server-Sent Events stream of snapshots.
///
/// This replaces polling `/api/session`, `/api/torrents` and `/api/errors` on a
/// timer. The three endpoints remain: they are the documented API, they are
/// what a script would use, and they are the fallback for a browser that
/// cannot open a stream.
///
/// The reason is not the JSON, which is tiny. It is that HTTP Basic auth
/// verifies the password with Argon2 on EVERY request - deliberately expensive,
/// measured here at ~21ms against ~0.8ms for a request that never reaches it.
/// Three of those every two seconds is about 3% of a core, continuously, for
/// each open tab. A stream pays it once, when it connects.
///
/// SSE rather than a WebSocket: this is one-way traffic - every action the page
/// takes is already a POST - and a plain GET inherits the Basic auth that a
/// WebSocket handshake cannot carry in a browser. It also needs no dependency
/// and reconnects by itself.
///
/// ponytail: one sampler per connection, so two open tabs sample twice. Fine
/// for a personal client; a shared broadcast is the upgrade if it ever matters.
async fn h_events(state: web::Data<AppState>) -> impl Responder {
    use futures::SinkExt;

    let (mut tx, rx) =
        futures::channel::mpsc::channel::<Result<web::Bytes, actix_web::Error>>(4);

    actix_web::rt::spawn(async move {
        // Dropped when this task ends, however it ends.
        let _viewer = Viewer::new();
        loop {
            let st = state.clone();
            let Ok(payload) = web::block(move || snapshot(&st)).await else {
                break;
            };
            let frame = format!("data: {payload}\n\n");
            // Fails once the browser has gone, which is how this task ends -
            // there is no other owner to tell it to stop.
            if tx.send(Ok(web::Bytes::from(frame))).await.is_err() {
                break;
            }
            tokio::time::sleep(EVENT_TICK).await;
        }
    });

    HttpResponse::Ok()
        .content_type("text/event-stream")
        // A cached or buffered event stream is not an event stream. The last
        // header is for reverse proxies, which buffer by default.
        .insert_header(("Cache-Control", "no-store"))
        .insert_header(("X-Accel-Buffering", "no"))
        .streaming(rx)
}

/// `GET /api/torrents` - one row per torrent, the same fields the main
/// window's list shows, with label ids already resolved to names.
async fn h_torrents(state: web::Data<AppState>) -> actix_web::Result<impl Responder> {
    let st = state.clone();
    let rows = web::block(move || torrent_rows(&st)).await?;

    Ok(web::Json(rows))
}

/// Drains this layer's error queue.
///
/// Draining, not peeking, and that is the contract: adds are fire-and-forget,
/// so this is where a failed magnet or a rejected .torrent surfaces, and two
/// HTTP clients polling it will each see a subset. One poller.
///
/// The desktop window is no longer one of them - it holds its own subscription
/// and sees every error regardless of what any web client does.
async fn h_errors(state: web::Data<AppState>) -> actix_web::Result<impl Responder> {
    let st = state.clone();
    let errors = web::block(move || drain_errors(&st)).await?;
    Ok(web::Json(serde_json::json!({ "errors": errors })))
}

// --- mutating handlers ------------------------------------------------------

/// serde default for `AddRequest::start`: a torrent added without saying
/// otherwise starts, which is what every client does.
fn default_start() -> bool {
    true
}

#[derive(Deserialize)]
struct AddRequest {
    magnet: Option<String>,
    /// base64-encoded `.torrent` contents. Base64 inside JSON rather than
    /// multipart: torrent files are kilobytes, and it saves a dependency and a
    /// second request shape.
    torrent_file: Option<String>,
    save_path: Option<String>,
    #[serde(default = "default_start")]
    start: bool,
    label_id: Option<i32>,
    only_files: Option<Vec<usize>>,
    #[serde(default)]
    top_of_queue: bool,
    #[serde(default)]
    stop_condition: crate::bittorrent::session::StopCondition,
    /// File index -> level, for anything but Normal - see
    /// `AddParams::file_priorities`. Keyed by string, as JSON keys are: serde
    /// can turn "3" into a number for a plain body, but not inside the
    /// untagged `OneOrMany` below, which refused every add that changed a
    /// priority. Parsed into indices in `h_add`.
    #[serde(default)]
    file_priorities: std::collections::HashMap<String, i64>,
}

/// One torrent, or a batch of them - the body of `/add` and `/inspect`.
///
/// Untagged so the original single-object body still works and a JSON array is
/// simply the new form. A separate endpoint or a version bump would be a lot of
/// ceremony for "the same thing, n times".
#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany<T> {
    // Boxed: a request carries a base64 torrent, so the Many variant would
    // otherwise be far smaller than One and clippy rightly objects.
    One(Box<T>),
    Many(Vec<T>),
}

impl<T> OneOrMany<T> {
    fn into_vec(self) -> Vec<T> {
        match self {
            OneOrMany::One(one) => vec![*one],
            OneOrMany::Many(many) => many,
        }
    }
}

/// Validate one request and turn it into something the session can add.
///
/// Split out from the handler so a batch validates every entry the same way a
/// single add does - the checks are the interesting part and there is now more
/// than one caller.
fn add_source(req: &mut AddRequest) -> actix_web::Result<AddTorrentSource> {
    match (req.magnet.take(), req.torrent_file.take()) {
        (Some(magnet), None) => {
            // Magnet scheme only. librqbit's from_url happily fetches http(s)
            // too, which would turn "add a torrent" into "make the server
            // issue a request to any URL I name" - including hosts only it can
            // reach. Support that deliberately or not at all.
            if !magnet.starts_with("magnet:") {
                return Err(ErrorBadRequest("magnet must start with 'magnet:'"));
            }
            Ok(AddTorrentSource::MagnetUri(magnet))
        }
        (None, Some(encoded)) => {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded.trim())
                .map_err(|e| ErrorBadRequest(format!("torrent_file is not valid base64: {e}")))?;
            if bytes.is_empty() {
                return Err(ErrorBadRequest("torrent_file decoded to zero bytes"));
            }
            Ok(AddTorrentSource::TorrentFileBytes(bytes))
        }
        _ => Err(ErrorBadRequest(
            "provide exactly one of 'magnet' or 'torrent_file'",
        )),
    }
}

/// One `.torrent` to look inside, base64 as everywhere else on this endpoint.
#[derive(Deserialize)]
struct InspectRequest {
    torrent_file: String,
}

#[derive(Serialize)]
struct InspectedFile {
    /// The file's index in the TORRENT, which is what `only_files` means -
    /// not its position in this list. Padding files are filtered out, so the
    /// two stopped being the same thing.
    index: usize,
    path: String,
    size: u64,
}

/// What a `.torrent` turns out to contain.
#[derive(Serialize)]
struct Inspected {
    name: String,
    total_size: i64,
    /// In metainfo order, minus padding files. Hand back each file's `index`
    /// in `only_files`, NOT its position here.
    files: Vec<InspectedFile>,
    /// `files` as the folding tree the page draws - see [`tree_json`].
    tree: serde_json::Value,
}

/// A file list as the rows of its folding tree, the same ones the desktop
/// draws (`crate::ui::filetree`), so the page does not rebuild them itself.
/// `index` is the position in the list handed in, `null` on a folder row;
/// `kind` names the file's icon.
fn tree_json<'a>(paths: impl Iterator<Item = &'a str>) -> serde_json::Value {
    use crate::ui::filetree::{file_kind, file_tree};
    file_tree(paths)
        .into_iter()
        .map(|r| {
            serde_json::json!({
                "index": r.index,
                "depth": r.depth,
                "name": r.name,
                "path": r.path,
                "guides": r.guides,
                "last": r.last,
                "kind": r.index.map(|_| file_kind(r.name)),
            })
        })
        .collect()
}

/// `POST /api/torrents/inspect` - read `.torrent` files without adding them.
///
/// This is what lets the web remote show the same name, size and file tree the
/// desktop Add dialog does, and tick files off before committing. Parsing here
/// rather than in the browser reuses [`crate::ui::torrentfile::parse`] - the
/// same function the desktop dialog uses, so the two cannot disagree about
/// what a torrent contains.
///
/// Adds nothing and touches no session state; it is a pure read of the bytes
/// posted to it. Magnets are not accepted: there is nothing to inspect until
/// their metadata resolves, which is why they skip this step entirely.
async fn h_inspect(body: web::Json<OneOrMany<InspectRequest>>) -> actix_web::Result<impl Responder> {
    let reqs = body.into_inner().into_vec();
    if reqs.is_empty() {
        return Err(ErrorBadRequest("no torrents given"));
    }

    let parsed = web::block(move || {
        reqs.into_iter()
            .enumerate()
            .map(|(i, req)| {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(req.torrent_file.trim())
                    .map_err(|e| format!("torrent {}: not valid base64: {e}", i + 1))?;
                let t = crate::ui::torrentfile::parse(&bytes)
                    .map_err(|e| format!("torrent {}: {e}", i + 1))?;
                let files: Vec<InspectedFile> = t
                    .files
                    .into_iter()
                    // Padding is an alignment artifact, not a file. Hidden
                    // here always: unlike the desktop list this is a picker,
                    // and there is nothing to pick.
                    .filter(|f| !f.padding)
                    .map(|f| InspectedFile {
                        index: f.index,
                        path: f.path,
                        size: f.size,
                    })
                    .collect();
                Ok(Inspected {
                    name: t.name,
                    total_size: t.total_size,
                    tree: tree_json(files.iter().map(|f| f.path.as_str())),
                    files,
                })
            })
            .collect::<Result<Vec<_>, String>>()
    })
    .await?
    .map_err(ErrorBadRequest)?;

    Ok(web::Json(parsed))
}

/// `POST /api/torrents` - add magnet links or uploaded `.torrent` files.
///
/// Takes either one request object or an array of them. Each entry names
/// exactly one of `magnet` / `torrent_file` and carries its own save path,
/// label and file selection, so a batch is not forced to share settings.
///
/// All-or-nothing on validation: every entry is checked before any is added,
/// so a typo in the eighth magnet does not leave seven added and the request
/// reported as failed. Nothing is partially applied.
async fn h_add(
    state: web::Data<AppState>,
    body: web::Json<OneOrMany<AddRequest>>,
) -> actix_web::Result<impl Responder> {
    let mut reqs = body.into_inner().into_vec();
    if reqs.is_empty() {
        return Err(ErrorBadRequest("no torrents given"));
    }

    let mut batch = Vec::with_capacity(reqs.len());
    for (i, req) in reqs.iter_mut().enumerate() {
        // Say which one, or a batch of twenty reports an unlocatable error.
        let source = add_source(req)
            .map_err(|e| ErrorBadRequest(format!("torrent {}: {e}", i + 1)))?;
        batch.push((
            source,
            AddParams {
                save_path: req.save_path.take(),
                start_torrent: req.start,
                only_files: req.only_files.take(),
                label_id: req.label_id,
                top_of_queue: req.top_of_queue,
                stop_condition: req.stop_condition,
                file_priorities: req
                    .file_priorities
                    .iter()
                    .filter_map(|(k, v)| Some((k.parse().ok()?, *v)))
                    .collect(),
            },
        ));
    }

    let count = batch.len();
    let st = state.clone();
    web::block(move || {
        for (source, params) in batch {
            st.session.add_torrent(source, params);
        }
    })
    .await?;

    // 202, not 200: add_torrent returns before the torrent exists. Resolving a
    // magnet's metadata can take minutes, or never finish. Poll /api/torrents
    // for arrival and /api/errors for failure.
    Ok(HttpResponse::Accepted().json(serde_json::json!({
        "status": "accepted",
        "count": count,
    })))
}

/// Run `op` for a torrent that exists and send what it returns as JSON, or
/// 404 for a hash that is not in the session. The read-side twin of
/// [`with_torrent`], on the blocking pool for the same reason.
async fn torrent_json<T, F>(
    state: &web::Data<AppState>,
    hash: String,
    op: F,
) -> actix_web::Result<HttpResponse>
where
    T: Serialize + Send + 'static,
    F: FnOnce(&AppState, &str) -> T + Send + 'static,
{
    let st = state.clone();
    let out = web::block(move || st.session.exists(&hash).then(|| op(&st, &hash)))
        .await?
        .ok_or_else(|| ErrorNotFound("no torrent with that info hash"))?;
    Ok(HttpResponse::Ok().json(out))
}

/// Run `op` against a torrent, 404ing if that hash is not in the session.
///
/// The `Session` mutators silently do nothing for an unknown hash - fine for
/// the UI, which can only pass hashes it just listed, but over HTTP a typo
/// would look exactly like success.
async fn with_torrent<F>(
    state: &web::Data<AppState>,
    hash: String,
    op: F,
) -> actix_web::Result<HttpResponse>
where
    F: FnOnce(&Session, &str) + Send + 'static,
{
    torrent_json(state, hash, move |st, h| op(&st.session, h))
        .await
        .map(|_| HttpResponse::NoContent().finish())
}


// --- the remote's half of the desktop's per-torrent controls -----------------
//
// Everything below mirrors something the desktop already does, and calls the
// same `Session` method it calls. Nothing here decides policy: a limit written
// from a phone has to behave exactly like the same limit set from the window,
// or one of the two is lying.

#[derive(Deserialize)]
struct QueueRequest {
    /// "top", "up", "down" or "bottom".
    to: crate::bittorrent::session::QueueMove,
}

/// `POST /api/torrents/{hash}/queue` - move one torrent in the queue.
async fn h_queue(
    state: web::Data<AppState>,
    hash: web::Path<String>,
    body: web::Json<QueueRequest>,
) -> actix_web::Result<HttpResponse> {
    let to = body.into_inner().to;
    with_torrent(&state, hash.into_inner(), move |s, h| {
        s.move_in_queue(h, to)
    })
    .await
}

/// `POST /api/torrents/{hash}/reannounce` - ask the trackers again now.
async fn h_reannounce(
    state: web::Data<AppState>,
    hash: web::Path<String>,
) -> actix_web::Result<HttpResponse> {
    with_torrent(&state, hash.into_inner(), |s, h| s.reannounce(h)).await
}

/// One file, for `GET /api/torrents/{hash}/files` and the plugin `files()`.
#[derive(Serialize)]
pub(crate) struct FileRow {
    index: usize,
    name: String,
    length: u64,
    progress: f32,
    /// 0 skip, 1 normal, 2 high, 3 maximum - the same scale the database and
    /// the desktop's Files tab use.
    priority: i64,
}

pub(crate) fn file_rows(session: &Session, hash: &str) -> Vec<FileRow> {
    let stored = session.file_priorities(hash);
    session
        .files(hash)
        .into_iter()
        .map(|f| FileRow {
            // The torrent's index, not the row's: hidden padding files would
            // shift every row after them onto the wrong file's priority.
            index: f.index,
            name: f.name,
            length: f.length,
            progress: f.progress,
            // Absent means nobody has touched it, which is Normal - only
            // rows that differ are stored.
            priority: stored
                .get(&f.index)
                .copied()
                .unwrap_or(crate::bittorrent::session::PRIORITY_NORMAL),
        })
        .collect()
}

/// A `Range: bytes=...` header as an inclusive (start, end), given the length.
///
/// Only the single-range forms a media player actually sends: `bytes=a-b`,
/// `bytes=a-` and the suffix form `bytes=-n`. A multi-range request would need a
/// multipart reply, which no player asks for, so it is refused rather than
/// half-answered. `None` means the header was absent or unusable and the whole
/// file should be sent.
fn parse_range(header: &str, len: u64) -> Option<(u64, u64)> {
    use actix_web::http::header::Range;
    match header.trim().parse::<Range>().ok()? {
        Range::Bytes(specs) if specs.len() == 1 => {
            let (start, end) = specs[0].to_satisfiable_range(len)?;
            (start <= end).then_some((start, end))
        }
        _ => None,
    }
}

/// A torrent filename, safe to put in a header.
///
/// Two separate problems, one answer:
///
/// * A header value may not contain a control character. `insert_header`
///   does not panic on one - it stores the error and the response becomes a
///   500 - so a torrent with a `\x01` in a filename turned the whole stream
///   into a server error instead of a download.
/// * `"` and `\` end the quoting in `Content-Disposition`, and CR/LF would
///   split the header outright.
///
/// Everything below `0x20`, plus DEL, plus the three quoting characters,
/// becomes `_`. Bytes above 0x7F are left alone: they are legal in a header
/// value as obs-text, and stripping them would mangle every non-Latin
/// filename there is.
fn safe_filename(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '"' | '\\' | '\x7f' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect()
}

/// A content type a media player will accept, from the file's extension.
///
/// Hand-rolled rather than a mime database: the list that matters for streaming
/// is short, and `application/octet-stream` is a fine answer for the rest -
/// players sniff the container anyway. `video/x-matroska` is the one worth
/// getting right, because browsers use it to decide they cannot play a file.
fn stream_content_type(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("mp4") | Some("m4v") => "video/mp4",
        Some("mkv") => "video/x-matroska",
        Some("webm") => "video/webm",
        Some("avi") => "video/x-msvideo",
        Some("mov") => "video/quicktime",
        Some("wmv") => "video/x-ms-wmv",
        Some("flv") => "video/x-flv",
        Some("mpg") | Some("mpeg") => "video/mpeg",
        Some("ts") | Some("m2ts") | Some("mts") => "video/mp2t",
        Some("ogv") => "video/ogg",
        Some("mp3") => "audio/mpeg",
        Some("flac") => "audio/flac",
        Some("aac") => "audio/aac",
        Some("m4a") => "audio/mp4",
        Some("opus") => "audio/opus",
        Some("ogg") | Some("oga") => "audio/ogg",
        Some("wav") => "audio/wav",
        Some("srt") => "application/x-subrip",
        Some("vtt") => "text/vtt",
        _ => "application/octet-stream",
    }
}

/// `GET|HEAD /api/torrents/{hash}/files/{index}/stream` - the file's bytes,
/// while it is still downloading.
///
/// This is what makes "watch it now" possible without NanoTorrent launching
/// anything: point VLC, mpv or a browser at this URL and the player does the
/// playing. librqbit's reader blocks on a piece it does not have yet and asks
/// for it, so seeking works on an incomplete file.
///
/// `Accept-Ranges` and 206 are not optional here. Players open the URL, read the
/// container header, and immediately seek - usually to the end, for the index of
/// an MP4 written that way. Answering 200-and-the-whole-file to every request
/// makes a player appear to hang while it downloads a film to reach the part you
/// asked for.
async fn h_stream(
    req: actix_web::HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<(String, usize)>,
) -> actix_web::Result<HttpResponse> {
    let (hash, index) = path.into_inner();

    let range_header = req
        .headers()
        .get(actix_web::http::header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    // Opened before the range is known to be satisfiable, because the file
    // length comes from the torrent. A HEAD gets the same open and drops it.
    let probe = state
        .session
        .stream_file(&hash, index, None)
        .ok_or_else(|| ErrorNotFound("no such torrent, file, or metadata not resolved yet"))?;
    let file_len = probe.file_len;
    let name = probe.name.clone();
    drop(probe);

    let range = match range_header.as_deref() {
        Some(h) => match parse_range(h, file_len) {
            Some(r) => Some(r),
            // A range header we understood but cannot satisfy. 416 with the real
            // length is what tells a player to ask again sensibly.
            None => {
                return Ok(HttpResponse::RangeNotSatisfiable()
                    .insert_header(("Content-Range", format!("bytes */{file_len}")))
                    .insert_header(("Accept-Ranges", "bytes"))
                    .finish());
            }
        },
        None => None,
    };

    let content_type = stream_content_type(&name);

    // An empty file has no last byte: `file_len - 1` would panic in a debug
    // build and wrap to 18 exabytes in a release one, and a zero-length file is
    // an ordinary thing for a torrent to contain. `parse_range` refused every
    // range against one above, so here it is always the whole, empty, file.
    let (start, end) = range.unwrap_or((0, file_len.saturating_sub(1)));
    let length = if file_len == 0 { 0 } else { end - start + 1 };

    let mut res = if range.is_some() {
        let mut r = HttpResponse::PartialContent();
        r.insert_header(("Content-Range", format!("bytes {start}-{end}/{file_len}")));
        r
    } else {
        HttpResponse::Ok()
    };
    res.insert_header(("Accept-Ranges", "bytes"))
        .insert_header(("Content-Length", length.to_string()))
        // inline, so a browser plays it rather than offering to save it. The
        // name is quoted and its own quotes stripped - torrent filenames are
        // hostile input and this one ends up in a header.
        .insert_header((
            "Content-Disposition",
            format!("inline; filename=\"{}\"", safe_filename(&name)),
        ))
        .content_type(content_type);

    if req.method() == actix_web::http::Method::HEAD || length == 0 {
        // SizedStream, not finish(): actix derives Content-Length from the body,
        // so an empty HEAD body answers `content-length: 0` and a player that
        // probes with HEAD first reads that as an empty file. SizedStream
        // declares the length the matching GET would send, and sends nothing -
        // which for an empty file is also the whole GET.
        return Ok(res.body(actix_web::body::SizedStream::new(
            length,
            futures::stream::empty::<Result<actix_web::web::Bytes, std::io::Error>>(),
        )));
    }

    let open = state
        .session
        .stream_file(&hash, index, range)
        .ok_or_else(|| ErrorNotFound("the torrent went away while opening the stream"))?;

    let body = futures::stream::unfold(open.chunks, |mut rx| async move {
        rx.recv()
            .await
            .map(|chunk| (chunk.map(actix_web::web::Bytes::from), rx))
    });
    Ok(res.streaming(body))
}

/// `GET /api/torrents/{hash}/peers` - who this torrent is talking to.
///
/// The desktop's Peers tab has always had this; the web API could describe a
/// torrent but not its swarm, which left a third-party dashboard unable to show
/// the one thing that explains a slow download.
///
/// The rows plugins get from `peers()`, plus `country`: the GeoIP database's
/// name for it, "" when GeoIP is off or does not know.
async fn h_peers(
    state: web::Data<AppState>,
    hash: web::Path<String>,
) -> actix_web::Result<HttpResponse> {
    torrent_json(&state, hash.into_inner(), |st, hash| {
        st.session
            .peers(hash)
            .into_iter()
            .map(|peer| {
                let country = st.geoip.lookup(&peer.addr).map(|(_, name)| name).unwrap_or_default();
                let mut row = serde_json::to_value(&peer).unwrap_or_default();
                row["country"] = country.into();
                row
            })
            .collect::<Vec<_>>()
    })
    .await
}

/// `GET /api/torrents/{hash}/magnet` - a magnet link for a torrent already here.
///
/// For exporting, or handing the same torrent to something else. Built from the
/// info hash and display name, which is all a magnet needs to be resolvable.
async fn h_magnet(
    state: web::Data<AppState>,
    hash: web::Path<String>,
) -> actix_web::Result<HttpResponse> {
    let st = state.clone();
    let hash = hash.into_inner();
    let uri = web::block(move || {
        st.session
            .torrent(&hash)
            .map(|t| st.session.magnet_uri(&hash, &t.name))
    })
    .await?
    .ok_or_else(|| ErrorNotFound("no torrent with that info hash"))?;

    Ok(HttpResponse::Ok().json(serde_json::json!({ "magnet": uri })))
}

/// `GET /api/torrents/{hash}/files` - the file list with its priorities, and
/// the same list as its folding tree (`tree`, see [`tree_json`]).
async fn h_files(
    state: web::Data<AppState>,
    hash: web::Path<String>,
) -> actix_web::Result<HttpResponse> {
    torrent_json(&state, hash.into_inner(), |st, hash| {
        let files = file_rows(&st.session, hash);
        let tree = tree_json(files.iter().map(|f| f.name.as_str()));
        serde_json::json!({ "files": files, "tree": tree })
    })
    .await
}

#[derive(Deserialize)]
struct FilePriorityRequest {
    index: usize,
    priority: i64,
}

/// `POST /api/torrents/{hash}/files` - set one file's priority.
async fn h_set_file_priority(
    state: web::Data<AppState>,
    hash: web::Path<String>,
    body: web::Json<FilePriorityRequest>,
) -> actix_web::Result<HttpResponse> {
    use crate::bittorrent::session::{PRIORITY_MAX, PRIORITY_SKIP};
    let req = body.into_inner();
    if !(PRIORITY_SKIP..=PRIORITY_MAX).contains(&req.priority) {
        return Err(ErrorBadRequest(
            "priority must be 0 (skip), 1 (normal), 2 (high) or 3 (maximum)",
        ));
    }
    with_torrent(&state, hash.into_inner(), move |s, h| {
        s.set_file_priority(h, req.index, req.priority);
    })
    .await
}

/// `GET /api/torrents/{hash}/trackers` - the Trackers tab, as data.
async fn h_trackers(
    state: web::Data<AppState>,
    hash: web::Path<String>,
) -> actix_web::Result<HttpResponse> {
    torrent_json(&state, hash.into_inner(), |st, hash| {
        st.session.tracker_rows(hash, &st.translator())
    })
    .await
}

#[derive(Deserialize)]
struct TrackerRequest {
    /// Add: the new URL. Edit: the replacement. Remove: the one to drop.
    url: String,
    /// Add only. Past the last tier means a new one, which is how "add a tier"
    /// is spelled - the same rule the desktop's picker follows.
    #[serde(default)]
    tier: usize,
    /// Edit only: the URL being replaced.
    #[serde(default)]
    from: Option<String>,
}

/// `POST /api/torrents/{hash}/trackers` - add one.
async fn h_add_tracker(
    state: web::Data<AppState>,
    hash: web::Path<String>,
    body: web::Json<TrackerRequest>,
) -> actix_web::Result<HttpResponse> {
    let req = body.into_inner();
    tracker_op(&state, hash.into_inner(), move |s, h| {
        s.add_tracker(h, req.url.trim(), req.tier)
    })
    .await
}

/// `POST /api/torrents/{hash}/trackers/edit` - replace one URL, keeping its
/// tier. Deliberately not a DELETE-then-POST: the tier would be lost.
async fn h_edit_tracker(
    state: web::Data<AppState>,
    hash: web::Path<String>,
    body: web::Json<TrackerRequest>,
) -> actix_web::Result<HttpResponse> {
    let req = body.into_inner();
    let Some(from) = req.from else {
        return Err(ErrorBadRequest("`from` is required when editing a tracker"));
    };
    tracker_op(&state, hash.into_inner(), move |s, h| {
        s.edit_tracker(h, &from, req.url.trim())
    })
    .await
}

/// Run a tracker edit that reports whether it took, as a 204 or a 400.
async fn tracker_op<F>(
    state: &web::Data<AppState>,
    hash: String,
    op: F,
) -> actix_web::Result<HttpResponse>
where
    F: FnOnce(&Session, &str) -> bool + Send + 'static,
{
    let st = state.clone();
    if web::block(move || st.session.exists(&hash) && op(&st.session, &hash)).await? {
        Ok(HttpResponse::NoContent().finish())
    } else {
        // One message for both causes: a URL that is not a tracker address,
        // and a torrent that is no longer there. The caller can tell which by
        // whether the torrent is still in its list.
        Err(ErrorBadRequest("not a usable tracker URL for that torrent"))
    }
}

/// `POST /api/torrents/{hash}/trackers/remove` - stop using one.
///
/// A POST rather than a DELETE because the URL travels in the body: it is long,
/// contains its own query string, and does not want percent-encoding twice.
async fn h_remove_tracker(
    state: web::Data<AppState>,
    hash: web::Path<String>,
    body: web::Json<TrackerRequest>,
) -> actix_web::Result<HttpResponse> {
    let url = body.into_inner().url;
    with_torrent(&state, hash.into_inner(), move |s, h| {
        s.remove_tracker(h, &url);
    })
    .await
}

#[derive(Serialize)]
struct TagsResponse {
    /// Every tag that exists, so the page can offer them all.
    all: Vec<String>,
    /// The ones on this torrent.
    on: Vec<String>,
    /// This torrent's own ratio limit. `null` follows the global setting.
    ratio_limit: Option<f64>,
    /// This torrent's own seeding time limit, in minutes. `null` follows the
    /// global setting.
    seed_time_limit: Option<i64>,
}

/// `GET /api/torrents/{hash}/tags` - tags and share limits.
///
/// One read for the whole panel rather than two: they are shown together and
/// change together, and a second round trip buys nothing.
async fn h_tags(
    state: web::Data<AppState>,
    hash: web::Path<String>,
) -> actix_web::Result<HttpResponse> {
    torrent_json(&state, hash.into_inner(), |st, hash| {
        let (ratio_limit, seed_time_limit) = st.session.share_overrides(hash);
        TagsResponse {
            all: st.cfg.get_tags().into_iter().map(|t| t.name).collect(),
            on: st.cfg.tags_for(hash).into_iter().map(|t| t.name).collect(),
            ratio_limit,
            seed_time_limit,
        }
    })
    .await
}

#[derive(Deserialize)]
struct TagsRequest {
    /// The complete set this torrent should carry. Names that do not exist yet
    /// are created, the same as typing a new one in Preferences.
    tags: Vec<String>,
}

/// `POST /api/torrents/{hash}/tags` - replace the torrent's tags.
async fn h_set_tags(
    state: web::Data<AppState>,
    hash: web::Path<String>,
    body: web::Json<TagsRequest>,
) -> actix_web::Result<HttpResponse> {
    let wanted: Vec<String> = body
        .into_inner()
        .tags
        .into_iter()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect();
    let cfg = state.cfg.clone();
    with_torrent(&state, hash.into_inner(), move |_, hash| {
        // Remove first, then add: a tag in both lists is left alone rather
        // than being taken off and put back.
        for tag in cfg.tags_for(hash) {
            if !wanted.contains(&tag.name) {
                cfg.remove_tag(hash, tag.id);
            }
        }
        for name in &wanted {
            if let Some(id) = cfg.ensure_tag(name) {
                cfg.add_tag(hash, id);
            }
        }
    })
    .await
}

#[derive(Deserialize)]
struct LimitsRequest {
    /// Stop seeding at this ratio. `null` follows the global setting, 0 means
    /// no limit at all - the same three-way the nullable column carries.
    #[serde(default, deserialize_with = "double_option")]
    ratio: Option<Option<f64>>,
    /// Stop seeding after this many minutes. Same three-way.
    #[serde(default, deserialize_with = "double_option")]
    seed_minutes: Option<Option<i64>>,
}

/// Tells "absent" from "present and null", which is what lets one endpoint set
/// either limit without disturbing the other.
fn double_option<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Deserialize::deserialize(d).map(Some)
}

/// `POST /api/torrents/{hash}/limits` - this torrent's own share limits.
async fn h_limits(
    state: web::Data<AppState>,
    hash: web::Path<String>,
    body: web::Json<LimitsRequest>,
) -> actix_web::Result<HttpResponse> {
    let req = body.into_inner();
    with_torrent(&state, hash.into_inner(), move |s, h| {
        if let Some(ratio) = req.ratio {
            s.set_ratio_limit(h, ratio);
        }
        if let Some(minutes) = req.seed_minutes {
            s.set_seed_time_limit(h, minutes);
        }
    })
    .await
}

#[derive(Deserialize)]
struct AltSpeedRequest {
    enabled: bool,
}

/// `POST /api/speed/alt` - the turtle button.
///
/// Writes the manual switch only. The schedule can also turn the alternative
/// limits on, and this must not silently turn that off - the scheduler would
/// put them straight back and the button would look broken.
async fn h_alt_speed(
    state: web::Data<AppState>,
    body: web::Json<AltSpeedRequest>,
) -> actix_web::Result<HttpResponse> {
    let on = body.into_inner().enabled;
    let st = state.clone();
    web::block(move || st.cfg.set("speed.alt_enabled", &on)).await?;
    Ok(HttpResponse::NoContent().finish())
}

/// `POST /api/torrents/{hash}/pause`
async fn h_pause(
    state: web::Data<AppState>,
    hash: web::Path<String>,
) -> actix_web::Result<HttpResponse> {
    with_torrent(&state, hash.into_inner(), |s, h| s.pause(h)).await
}

/// `POST /api/torrents/{hash}/resume`
async fn h_resume(
    state: web::Data<AppState>,
    hash: web::Path<String>,
) -> actix_web::Result<HttpResponse> {
    with_torrent(&state, hash.into_inner(), |s, h| s.resume(h)).await
}

#[derive(Deserialize)]
struct RemoveQuery {
    /// Defaults to false. Deleting data is the destructive option, so it has
    /// to be asked for by name rather than being the default for a DELETE.
    #[serde(default)]
    delete_files: bool,
}

/// `DELETE /api/torrents/{hash}` - remove a torrent, and its data only when
/// `?delete_files=true` says so explicitly.
async fn h_remove(
    state: web::Data<AppState>,
    hash: web::Path<String>,
    query: web::Query<RemoveQuery>,
) -> actix_web::Result<HttpResponse> {
    let delete_files = query.delete_files;
    with_torrent(&state, hash.into_inner(), move |s, h| {
        s.remove(h, delete_files)
    })
    .await
}

#[derive(Deserialize)]
struct LocationRequest {
    path: String,
}

/// `POST /api/torrents/{hash}/location` - point a torrent at data that has
/// already been moved, leaving the data alone.
///
/// The path must be absolute: a relative one would resolve against whatever
/// directory the process happens to be running in, which is not something the
/// caller can see.
async fn h_set_location(
    state: web::Data<AppState>,
    hash: web::Path<String>,
    body: web::Json<LocationRequest>,
) -> actix_web::Result<HttpResponse> {
    let path = body.into_inner().path;
    if !std::path::Path::new(&path).is_absolute() {
        return Err(ErrorBadRequest("path must be absolute"));
    }
    with_torrent(&state, hash.into_inner(), move |s, h| s.set_location(h, &path)).await
}

#[derive(Deserialize)]
struct RenameRequest {
    /// Empty goes back to the name in the torrent's metadata.
    name: String,
    /// Also rename the folder the files are in, to the same name.
    #[serde(default)]
    folder: bool,
}

/// `GET /api/torrents/{hash}/rename` - whether the torrent has a folder of
/// its own that a rename could take along (multi-file torrents only).
async fn h_rename_info(
    state: web::Data<AppState>,
    hash: web::Path<String>,
) -> actix_web::Result<HttpResponse> {
    torrent_json(&state, hash.into_inner(), |st, h| {
        serde_json::json!({ "folder": st.session.rename_folder_target(h).is_some() })
    })
    .await
}

/// `POST /api/torrents/{hash}/rename` - give a torrent a name of its own, and
/// with `folder` its folder too. The name sticks even if the folder would not
/// rename; `folder_error` then says why, so the caller can offer to put the
/// old name back, as the desktop does.
async fn h_rename(
    state: web::Data<AppState>,
    hash: web::Path<String>,
    body: web::Json<RenameRequest>,
) -> actix_web::Result<HttpResponse> {
    let RenameRequest { name, folder } = body.into_inner();
    if folder && !crate::bittorrent::session::is_plain_name(name.trim()) {
        return Err(ErrorBadRequest("a folder name cannot contain a path"));
    }
    torrent_json(&state, hash.into_inner(), move |st, h| {
        // The folder first, as on the desktop: see `open_rename`.
        let folder_error = folder.then(|| st.session.rename_folder(h, &name, false).err()).flatten();
        st.session.rename(h, &name);
        serde_json::json!({ "folder_error": folder_error })
    })
    .await
}

// --- settings ---------------------------------------------------------------

#[derive(Serialize)]
struct SettingDto {
    name: String,
    /// Current value, rendered exactly as `--set` would accept it back.
    value: String,
    /// bool | int | text | dir | choice
    kind: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    options: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    labels: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max: Option<i64>,
    #[serde(skip_serializing_if = "str::is_empty")]
    unit: &'static str,
    description: String,
}

// --- plugins ---------------------------------------------------------------
//
// A plugin's surface is held by the plugin host (`plugins::ui`), not by the
// desktop window - the window reads a snapshot and posts events back. These
// three routes do exactly the same thing, so a plugin written for the
// desktop shows up in the browser with no changes and no new permission: it is
// still `ui`, still the same list-and-buttons shape.

#[derive(Serialize)]
struct PluginListDto {
    name: String,
    /// On beside the search plugin that replaced it.
    replaced: bool,
    /// The newer version NanoTorrent carries of it, if it carries one.
    shipped: Option<String>,
    /// The plugin's own window title, empty when it has declared no window.
    title: String,
    configurable: bool,
    /// The plugin's own icon as SVG path data, empty when it declared none.
    /// Drawn by the web interface at 16x16; see `ui_icon` in plugins/api.rs,
    /// which is also what guarantees this cannot carry markup.
    icon: String,
    /// The user's switch. Independent of whether it compiles: a broken plugin
    /// stays on and shows its error, because switching it off would hide the
    /// problem.
    enabled: bool,
    /// True once it is running and has declared a window - only then is there
    /// anything to open.
    has_window: bool,
    /// Why it will not run, if it will not.
    error: Option<String>,
    /// Waiting for its permissions to be approved. The web interface can
    /// switch a plugin on, but deliberately cannot approve one: consent to
    /// what a script may reach is asked for at the machine it runs on.
    needs_approval: bool,
    /// What its header asks for, in words.
    permissions: Vec<String>,
    /// Its `version:` header line.
    version: Option<String>,
}

#[derive(Serialize)]
struct PluginSurfaceDto {
    name: String,
    #[serde(flatten)]
    ui: crate::plugins::ui::PluginUi,
}

/// Refuse anything the plugin host does not already know about.
///
/// Without this the name from the URL would reach `ui::post` unchecked, and a
/// plugin that is disabled - or was never installed - would look to the host
/// like one that simply had nothing on its surface.
fn known_plugin(name: &str) -> bool {
    crate::plugins::ui::windows().iter().any(|w| w.name == name)
        // A plugin may offer items on a file's context menu and have no window
        // at all - handing a file to a media player needs no window. Its
        // clicks still have to reach it.
        || crate::plugins::ui::file_menu_items().iter().any(|m| m.plugin == name)
        // Likewise the torrent menu and the details panel.
        || crate::plugins::ui::torrent_menu_items().iter().any(|m| m.plugin == name)
        || crate::plugins::ui::details_sections("").iter().any(|d| d.plugin == name)
        // And one whose only surface is its settings form.
        || crate::plugins::ui::configurable(name)
}

/// `GET /api/plugins` - every plugin in the folder, running or not.
///
/// The whole folder rather than only the ones with a window: "which plugins do
/// I have, and are they on" is the question the button is answering, and a
/// plugin that is switched off has no window by definition - listing only
/// windows would make a disabled plugin look like one that does not exist.
async fn h_plugins(state: web::Data<AppState>) -> actix_web::Result<HttpResponse> {
    let dir = crate::plugins::plugin_dir(&state.env);
    let windows = crate::plugins::ui::windows();

    let list: Vec<PluginListDto> = crate::plugins::scan(&dir, &state.cfg)
        .into_iter()
        .map(|p| {
            let window = windows.iter().find(|w| w.name == p.name);
            PluginListDto {
                title: window.map(|w| w.title.clone()).unwrap_or_default(),
                // Asked of the host, not the window: a plugin can be
                // configurable without having a window of its own.
                configurable: crate::plugins::ui::configurable(&p.name),
                icon: window.map(|w| w.icon.clone()).unwrap_or_default(),
                has_window: window.is_some(),
                enabled: p.enabled,
                error: p.error,
                needs_approval: !p.granted,
                permissions: p.requested.iter().map(|x| x.tag().to_owned()).collect(),
                version: p.version,
                replaced: p.replaced,
                shipped: p.shipped,
                name: p.name,
            }
        })
        .collect();
    Ok(HttpResponse::Ok().json(list))
}

#[derive(Deserialize)]
struct EnabledBody {
    enabled: bool,
}

/// `GET /api/plugins/file-menu` - what plugins offer on a file's context menu.
///
/// Flat, across every plugin, because that is how it is drawn: one menu on one
/// file, not a menu per plugin. Empty for a session with no plugins, which is
/// the usual one, and the browser then draws no menu at all.
async fn h_plugin_file_menu() -> actix_web::Result<HttpResponse> {
    Ok(HttpResponse::Ok().json(crate::plugins::ui::file_menu_items()))
}

/// `GET /api/plugins/details/{hash}` - what plugins say about one torrent,
/// for the details dialog's Plugins tab.
///
/// `?ask=1` asks them first - the dialog sends it when the tab is opened or
/// the torrent changes, then polls without it until the answers are in.
async fn h_plugin_details(
    hash: web::Path<String>,
    query: web::Query<std::collections::HashMap<String, String>>,
) -> actix_web::Result<HttpResponse> {
    let hash = hash.into_inner();
    if query.get("ask").is_some_and(|v| v == "1") {
        crate::plugins::ui::request_details(&hash, crate::plugins::ui::Origin::Web);
    }
    Ok(HttpResponse::Ok().json(crate::plugins::ui::details_sections(&hash)))
}

/// `GET /api/search/engines` - the search engines plugins provide.
async fn h_search_engines() -> actix_web::Result<HttpResponse> {
    Ok(HttpResponse::Ok().json(crate::plugins::search::engines()))
}

#[derive(Deserialize)]
struct SearchBody {
    query: String,
    #[serde(default)]
    category: String,
    /// One engine's id; empty asks them all.
    #[serde(default)]
    engine: String,
}

/// `POST /api/search` - start a search, and hand back its id to read the
/// results from. 404 when no engine searches that category.
async fn h_search_start(body: web::Json<SearchBody>) -> actix_web::Result<HttpResponse> {
    let engines: Vec<String> = if body.engine.is_empty() { Vec::new() } else { vec![body.engine.clone()] };
    match crate::plugins::search::start(&body.query, &body.category, &engines) {
        Some(id) => Ok(HttpResponse::Ok().json(serde_json::json!({ "id": id }))),
        None => Err(ErrorNotFound("no search engine to ask")),
    }
}

/// `GET /api/search/{id}` - a search's results so far, and whether more may
/// come.
async fn h_search_get(id: web::Path<u64>) -> actix_web::Result<HttpResponse> {
    let search = crate::plugins::search::get(id.into_inner()).ok_or_else(|| ErrorNotFound("no such search"))?;
    let running = search.running();
    let mut value = serde_json::to_value(search).map_err(actix_web::error::ErrorInternalServerError)?;
    value["running"] = serde_json::Value::Bool(running);
    Ok(HttpResponse::Ok().json(value))
}

/// `POST /api/search/{id}/stop`
async fn h_search_stop(id: web::Path<u64>) -> actix_web::Result<HttpResponse> {
    crate::plugins::search::stop(id.into_inner());
    Ok(HttpResponse::NoContent().finish())
}

#[derive(Deserialize)]
struct SearchDownloadBody {
    engine: String,
    link: String,
}

/// `POST /api/search/download` - add a result: handed to the engine that
/// found it, which may fetch it its own way, and otherwise added as a link.
async fn h_search_download(body: web::Json<SearchDownloadBody>) -> actix_web::Result<HttpResponse> {
    if crate::plugins::search::download(&body.engine, &body.link) {
        Ok(HttpResponse::Accepted().finish())
    } else {
        Err(ErrorNotFound("no plugin host to take it"))
    }
}

#[derive(Deserialize)]
struct InstallBody {
    /// Fetch it from here...
    #[serde(default)]
    url: String,
    /// ...or take it as sent: the file's name and its bytes in base64.
    #[serde(default)]
    file_name: String,
    #[serde(default)]
    content: String,
}

/// `POST /api/plugins/install` - put a plugin in the folder, from a URL or
/// as uploaded. Never over one that is there, and never approved: one that
/// asks for permissions waits for Preferences on the desktop, as any other.
async fn h_plugin_install(
    state: web::Data<AppState>,
    body: web::Json<InstallBody>,
) -> actix_web::Result<HttpResponse> {
    let dir = crate::plugins::plugin_dir(&state.env);
    let body = body.into_inner();
    let result = if body.url.trim().is_empty() {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(body.content.trim())
            .map_err(|e| ErrorBadRequest(format!("content is not valid base64: {e}")))?;
        let (cfg, dir, name) = (state.cfg.clone(), dir.clone(), body.file_name);
        // A compile and file writes: off the async workers.
        web::block(move || crate::plugins::install::install_new(&cfg, &dir, &name, &bytes, None, true))
            .await
            .map_err(actix_web::error::ErrorInternalServerError)?
    } else {
        let fetch = crate::plugins::install::fetcher(state.session.handle(), &state.cfg).map_err(ErrorBadRequest)?;
        let (cfg, dir, url) = (state.cfg.clone(), dir.clone(), body.url.trim().to_owned());
        web::block(move || crate::plugins::install::install_url(&cfg, &fetch, &dir, &url, true))
            .await
            .map_err(actix_web::error::ErrorInternalServerError)?
    };
    let name = result.map_err(ErrorBadRequest)?;
    crate::plugins::reload(state.session.clone(), state.cfg.clone(), state.env.clone());
    Ok(HttpResponse::Ok().json(serde_json::json!({ "name": name })))
}

/// `POST /api/plugins/update` - install the newer copy of every plugin that
/// names where its updates are. Answers with what changed or failed.
async fn h_plugin_update(state: web::Data<AppState>) -> actix_web::Result<HttpResponse> {
    let dir = crate::plugins::plugin_dir(&state.env);
    let fetch = crate::plugins::install::fetcher(state.session.handle(), &state.cfg).map_err(ErrorBadRequest)?;
    let done = web::block(move || crate::plugins::install::update_all(&fetch, &dir))
        .await
        .map_err(actix_web::error::ErrorInternalServerError)?;
    if done.iter().any(|u| u.error.is_none()) {
        crate::plugins::reload(state.session.clone(), state.cfg.clone(), state.env.clone());
    }
    Ok(HttpResponse::Ok().json(done))
}

/// `POST /api/plugins/{name}/shipped` - put the newer copy NanoTorrent
/// carries of this plugin in place of the one in the folder. Nothing is
/// approved: a copy asking for more waits for Preferences on the desktop.
async fn h_plugin_shipped(state: web::Data<AppState>, name: web::Path<String>) -> actix_web::Result<HttpResponse> {
    let dir = crate::plugins::plugin_dir(&state.env);
    let name = name.into_inner();
    if !crate::plugins::scan(&dir, &state.cfg).iter().any(|p| p.name == name && p.shipped.is_some()) {
        return Err(ErrorNotFound("no newer copy of that plugin ships with NanoTorrent"));
    }
    web::block(move || crate::plugins::install_shipped(&dir, &name))
        .await
        .map_err(actix_web::error::ErrorInternalServerError)?
        .map_err(ErrorBadRequest)?;
    crate::plugins::reload(state.session.clone(), state.cfg.clone(), state.env.clone());
    Ok(HttpResponse::NoContent().finish())
}

/// `POST /api/plugins/{name}/enabled` - switch one plugin on or off.
///
/// Reloads the host, so the change takes effect now rather than at the next
/// start - the same thing the Preferences checkbox does. Approval is NOT
/// granted here: switching a plugin on that has never been approved leaves it
/// waiting, which is the point.
async fn h_plugin_enabled(
    state: web::Data<AppState>,
    name: web::Path<String>,
    body: web::Json<EnabledBody>,
) -> actix_web::Result<HttpResponse> {
    let name = name.into_inner();
    let dir = crate::plugins::plugin_dir(&state.env);

    // Only a plugin that is actually in the folder. Without this the name from
    // the URL would be written straight into the disabled list, which would
    // then carry entries for files that never existed.
    if !crate::plugins::scan(&dir, &state.cfg).iter().any(|p| p.name == name) {
        return Err(ErrorNotFound("no such plugin"));
    }

    crate::plugins::set_enabled(&state.cfg, &name, body.enabled);
    crate::plugins::reload(state.session.clone(), state.cfg.clone(), state.env.clone());
    Ok(HttpResponse::NoContent().finish())
}

/// `GET /api/plugins/{name}` - one plugin's surface as it stands now.
async fn h_plugin(name: web::Path<String>) -> actix_web::Result<HttpResponse> {
    let name = name.into_inner();
    let ui = crate::plugins::ui::snapshot(&name)
        .filter(|u| u.has_window())
        .ok_or_else(|| ErrorNotFound("no such plugin, or it has no window"))?;

    Ok(HttpResponse::Ok().json(PluginSurfaceDto { name, ui }))
}

/// `POST /api/plugins/{name}/event` - a click, in the plugin's own terms.
///
/// Fire and forget, exactly as the desktop window does: the plugin runs on the
/// host's own thread and reports by updating its surface, which the next GET
/// picks up. Waiting for it here would tie a browser request to however long
/// someone's script decides to take.
async fn h_plugin_event(
    name: web::Path<String>,
    body: web::Json<serde_json::Map<String, serde_json::Value>>,
) -> actix_web::Result<HttpResponse> {
    // The plugin is the one in the URL, whatever the body says: it goes in
    // over any `plugin` the request carried, and the rest of the body must
    // then be one of the events the window itself could raise.
    let plugin = name.into_inner();
    let mut body = body.into_inner();
    body.insert(String::from("plugin"), serde_json::Value::from(plugin.clone()));
    let event: crate::plugins::ui::UiEvent =
        serde_json::from_value(serde_json::Value::Object(body)).map_err(ErrorBadRequest)?;
    if !known_plugin(&plugin) {
        return Err(ErrorNotFound("no such plugin, or it has no window"));
    }

    // From a browser, so `ui_show()` inside the plugin's handler stays a
    // no-op: the browser opens its own panel, and nobody asked for a window on
    // the machine running the session.
    crate::plugins::ui::post_from(crate::plugins::ui::Origin::Web, event);
    Ok(HttpResponse::Accepted().finish())
}

#[derive(Serialize)]
struct SectionDto {
    #[serde(skip)]
    key: &'static str,
    name: String,
    settings: Vec<SettingDto>,
}

/// `GET /api/settings` - every preference, grouped the way Preferences groups
/// them.
///
/// Built from the same registry the command line uses, so the three surfaces
/// cannot drift: adding a setting there makes it appear here with the right
/// control and the right validation, with nothing to change in this file.
async fn h_settings(state: web::Data<AppState>) -> actix_web::Result<HttpResponse> {
    let tr = state.translator();
    let mut sections: Vec<SectionDto> = Vec::new();

    for s in crate::cli::SETTINGS {
        let f = crate::cli::field(s);
        let dto = SettingDto {
            name: String::from(s.name),
            value: crate::cli::show(&state.cfg, s),
            kind: f.kind,
            options: f.options,
            labels: f.labels,
            min: f.min,
            max: f.max,
            unit: f.unit,
            description: crate::cli::description(s, &tr),
        };
        // Grouped by walking the registry in order, which is already grouped -
        // so the drawer's sections match the Preferences tabs without a second
        // list to keep in step.
        match sections.last_mut() {
            Some(last) if last.key == s.section => last.settings.push(dto),
            _ => sections.push(SectionDto {
                key: s.section,
                name: tr.i18n(s.section),
                settings: vec![dto],
            }),
        }
    }

    Ok(HttpResponse::Ok().json(sections))
}

#[derive(Deserialize)]
struct SettingRequest {
    name: String,
    value: String,
}

/// `POST /api/settings` - change one preference.
///
/// One at a time rather than a whole document: each value is validated on its
/// own terms and a rejected one has to name itself, which a bulk write cannot
/// do without inventing a per-field error shape.
///
/// Note that `web-*` changes are stored but NOT applied to the running server -
/// restarting the interface out from under the request that changed it would
/// answer with a dropped connection. They take effect the next time it starts.
async fn h_set_setting(
    state: web::Data<AppState>,
    body: web::Json<SettingRequest>,
) -> actix_web::Result<HttpResponse> {
    let body = body.into_inner();
    let setting = crate::cli::find(&body.name)
        .ok_or_else(|| ErrorBadRequest(format!("unknown setting '{}'", body.name)))?;

    let tr = state.translator();
    crate::cli::set(&state.cfg, setting, &body.value, &tr)
        .map_err(|e| ErrorBadRequest(format!("{e:#}")))?;

    Ok(HttpResponse::Ok().json(serde_json::json!({
        "name": setting.name,
        "value": crate::cli::show(&state.cfg, setting),
    })))
}

/// `POST /api/settings/apply` - make the stored settings take effect now.
///
/// The same rebuild the desktop does when Preferences is accepted: the librqbit
/// session is torn down and recreated from the settings, so rate limits, DHT,
/// PeX, encryption and the proxy change without restarting the application.
///
/// The `webui.*` settings are the exception and are NOT applied here. Restarting
/// the HTTP server from inside one of its own requests would answer that request
/// by dropping the connection; they take effect when NanoTorrent next starts.
async fn h_apply_settings(state: web::Data<AppState>) -> actix_web::Result<HttpResponse> {
    state.session.apply_settings(&state.env, &state.cfg);
    // `start-with-system` is a file or registry value, not engine state.
    let cfg = state.cfg.clone();
    web::block(move || crate::core::autostart::sync(&cfg)).await?;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "applied": true })))
}

// --- filesystem handlers ----------------------------------------------------

/// `GET /api/fs/roots` - where the save path browser starts: the default
/// download directory.
async fn h_fs_roots() -> actix_web::Result<impl Responder> {
    Ok(web::Json(web::block(fs::roots).await?))
}

/// `GET /api/fs/list?path=...` - directories under one path, for picking a
/// save location. Files are not listed; only somewhere to put them.
async fn h_fs_list(query: web::Query<fs::PathRequest>) -> actix_web::Result<impl Responder> {
    let path = query.into_inner().path;
    let listing = web::block(move || fs::list(&path)).await?.map_err(ErrorBadRequest)?;
    Ok(web::Json(listing))
}

/// `GET /api/fs/free?path=...` - bytes free on the volume an add would save
/// to, the default save path when `path` is empty. `null` when it cannot be
/// told, which the page shows as nothing rather than as zero.
async fn h_fs_free(
    state: web::Data<AppState>,
    query: web::Query<std::collections::HashMap<String, String>>,
) -> actix_web::Result<impl Responder> {
    let path = match query.get("path").map(|p| p.trim()).unwrap_or_default() {
        "" => crate::bittorrent::session::default_save_path(&state.cfg),
        p => std::path::PathBuf::from(p),
    };
    let free = web::block(move || crate::core::utils::disk_space(&path).map(|(free, _)| free)).await?;
    Ok(web::Json(serde_json::json!({ "free": free })))
}

/// `POST /api/fs/mkdir` - create a directory so a torrent can be pointed at
/// somewhere that does not exist yet.
async fn h_fs_mkdir(body: web::Json<fs::PathRequest>) -> actix_web::Result<impl Responder> {
    let path = body.into_inner().path;
    let listing = web::block(move || fs::mkdir(&path)).await?.map_err(ErrorBadRequest)?;
    Ok(HttpResponse::Created().json(listing))
}

// --- server -----------------------------------------------------------------

/// Stop a running web interface.
///
/// `ServerHandle::stop` is async, but all it awaits is a tokio oneshot the
/// server's own thread completes, which needs no runtime - so a plain
/// `block_on` drives it from the UI thread. Waited for so the port is free
/// before the caller rebinds it; respawning on the same port otherwise races
/// the old listener. Graceful, so a request in flight when someone presses Ok
/// in Preferences finishes rather than being cut.
fn stop(handle: ServerHandle) {
    // No server, no tokens: a plugin asking for a stream URL after this gets
    // "" back rather than a URL into a closed port.
    streamtoken::unpublish();
    futures::executor::block_on(handle.stop(true));
}

/// Stop whatever is running and start again from the current settings.
///
/// Returns the new handle, or `None` when the interface is now disabled.
pub fn restart(
    current: Option<ServerHandle>,
    session: Arc<Session>,
    cfg: Arc<Configuration>,
    env: Arc<Environment>,
    geoip: Arc<crate::core::geoip::GeoIp>,
) -> Result<Option<ServerHandle>> {
    if let Some(handle) = current {
        stop(handle);
    }
    spawn(session, cfg, env, geoip)
}

/// Start the web interface if it is enabled and configured.
///
/// `Ok(None)` means "switched off", which is not an error. An `Err` means it
/// was asked for and could not be started - the caller decides how loudly to
/// say so, because that is fatal headless and merely bad on Windows.
pub fn spawn(
    session: Arc<Session>,
    cfg: Arc<Configuration>,
    env: Arc<Environment>,
    geoip: Arc<crate::core::geoip::GeoIp>,
) -> Result<Option<ServerHandle>> {
    let wc = WebConfig::load(&cfg);
    if !wc.enabled {
        return Ok(None);
    }

    let creds = Credentials {
        username: wc.username.clone(),
        password_hash: wc.password_hash.clone(),
    };
    anyhow::ensure!(
        creds.is_configured(),
        "the web interface is enabled but has no password set (webui.password_hash is empty). \
         Set one before it will listen - an open port here is a remote file manager."
    );

    // Plaintext on anything but loopback would put those credentials on the
    // wire in the clear. Refuse rather than warn: the setting combination is
    // almost certainly a mistake, and it is one that cannot be taken back once
    // someone has sniffed it.
    anyhow::ensure!(
        !(wc.tls == TlsMode::Off && wc.is_exposed()),
        "refusing to serve the web interface without TLS on {} - Basic auth credentials \
         would be sent in clear text. Use webui.tls_mode = self-signed, or bind to 127.0.0.1.",
        wc.bind_address
    );

    let data_dir = env.get_application_data_path();
    let tls_config = match &wc.tls {
        TlsMode::Off => None,
        TlsMode::SelfSigned => Some(tls::self_signed(&data_dir)?),
        TlsMode::Custom { cert, key } => {
            anyhow::ensure!(
                !cert.as_os_str().is_empty() && !key.as_os_str().is_empty(),
                "webui.tls_mode is 'custom' but webui.tls_cert_path / webui.tls_key_path are empty"
            );
            Some(tls::from_pem(cert, key)?)
        }
    };

    // Hand the handle back to the caller synchronously, so a bind failure is
    // reported at startup rather than vanishing into a detached thread.
    let (tx, rx) = std::sync::mpsc::channel::<Result<ServerHandle>>();
    let scheme = if tls_config.is_some() { "https" } else { "http" };
    // Cloned because the thread below outlives this scope.
    let server_wc = wc.clone();

    std::thread::Builder::new()
        .name(String::from("nt-webui"))
        .spawn(move || {
            let system = actix_web::rt::System::new();
            system.block_on(async move {
                match build(session, cfg, env, geoip, creds, tls_config, &server_wc) {
                    Ok(server) => {
                        let _ = tx.send(Ok(server.handle()));
                        if let Err(err) = server.await {
                            tracing::error!("web interface stopped: {err}");
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err));
                    }
                }
            });
        })
        .context("could not start the web interface thread")?;

    let handle = rx
        .recv()
        .context("the web interface thread died before reporting readiness")??;

    tracing::info!("web interface listening on {scheme}://{}", wc.socket_addr());
    if wc.tls == TlsMode::SelfSigned
        && let Some(fp) = tls::fingerprint(&tls::cert_path(&data_dir))
    {
        // So the browser's warning can be checked rather than clicked through.
        tracing::info!("web interface certificate SHA-256: {fp}");
    }

    Ok(Some(handle))
}

/// Assemble the router, bind the socket and return the unstarted server.
///
/// Split out from [`spawn`] so binding fails here, on the caller's thread,
/// with a real error - inside the server thread it would only reach a log line
/// nobody is watching.
fn build(
    session: Arc<Session>,
    cfg: Arc<Configuration>,
    env: Arc<Environment>,
    geoip: Arc<crate::core::geoip::GeoIp>,
    creds: Credentials,
    tls_config: Option<rustls::ServerConfig>,
    wc: &WebConfig,
) -> Result<actix_web::dev::Server> {
    let addr = wc.socket_addr();
    let addr = addr.as_str();
    // Subscribed once for the lifetime of the server, not per request: a
    // per-request subscription would only ever see events raised while that
    // one request was in flight.
    let errors = Arc::new(std::sync::Mutex::new(session.subscribe()));
    // One store for every worker, like `attempts` below: a per-worker map would
    // mean a token minted on one connection and used on the next was unknown.
    let stream_tokens = Arc::new(streamtoken::StreamTokens::default());
    // Published so a plugin can mint a token without going through HTTP - see
    // `stream_url` in the plugin API. Replaced on every start, so a token from
    // a previous run of the server is not honoured by this one.
    streamtoken::publish(stream_tokens.clone());
    let state = web::Data::new(AppState {
        session,
        cfg,
        env,
        errors,
        stream_tokens: stream_tokens.clone(),
        geoip,
    });
    let creds = web::Data::new(creds);
    // Built out here, not in the factory closure: the closure runs once per
    // worker, so constructing it there would give each worker its own counter
    // and multiply the real attempt limit by the worker count.
    let attempts = web::Data::new(auth::Attempts::new(wc.advanced));

    let body_limit = MAX_BODY_MB * 1024 * 1024;
    // Present only when the qBittorrent API is on: the auth middleware takes
    // its presence as the switch, so the cookie door does not exist otherwise.
    let sids = wc.qbittorrent_api.then(|| web::Data::new(qbt::Sids(Default::default(), tls_config.is_some())));

    // A factory rather than an App: each worker builds its own from it, and the
    // HTTPS listener below needs one too.
    let app = move || make_app(state.clone(), creds.clone(), attempts.clone(), sids.clone(), body_limit);

    let server = match tls_config {
        None => HttpServer::new(app)
            .client_request_timeout(CLIENT_REQUEST_TIMEOUT)
            .client_disconnect_timeout(CLIENT_DISCONNECT_TIMEOUT)
            .keep_alive(KEEP_ALIVE)
            .max_connections(MAX_CONNECTIONS)
            .workers(WORKERS)
            .shutdown_timeout(SHUTDOWN_TIMEOUT_SECS)
            // The app's, not actix's: left on, a stop signal stopped only the
            // web server and the window ran on (see spawn_stop_signals).
            .disable_signals()
            .bind(addr)
            .with_context(|| format!("cannot bind the web interface to {addr}"))?
            .run(),
        Some(config) => https_server(addr, config, app)?,
    };
    Ok(server)
}

/// Everything a request meets: the shared state, the middleware and every
/// route. One function for the server and for the endpoint tests, so what is
/// tested is what is served.
fn make_app(
    state: web::Data<AppState>,
    creds: web::Data<Credentials>,
    attempts: web::Data<auth::Attempts>,
    sids: Option<web::Data<qbt::Sids>>,
    body_limit: usize,
) -> App<
    impl actix_web::dev::ServiceFactory<
        actix_web::dev::ServiceRequest,
        Config = (),
        Response = actix_web::dev::ServiceResponse,
        Error = actix_web::Error,
        InitError = (),
    >,
> {
    App::new()
        .app_data(state.clone())
        .app_data(creds.clone())
        .app_data(attempts.clone())
        // On every response, not just the page: the stream endpoint serves
        // bytes out of a stranger's torrent under a content type this
        // server chose, and "the browser will not sniff past it" should not
        // depend on which handler answered.
        .wrap(actix_web::middleware::DefaultHeaders::new()
            .add(("X-Content-Type-Options", "nosniff")))
        .wrap(from_fn(auth::require_auth))
        // A .torrent with thousands of files runs to a few MB once
        // base64'd; actix's 2 KB default would reject them. Still a cap,
        // because an unbounded body is free memory for anyone with the
        // password.
        .app_data(web::JsonConfig::default().limit(body_limit))
        // Before the `/api` scope, which would otherwise claim `/api/v2`
        // by prefix and answer every call there with a 404.
        .configure(|c| {
            if let Some(sids) = sids.clone() {
                qbt::configure(c, sids, body_limit);
            }
        })
        .route("/", web::get().to(h_index))
        .route("/favicon.ico", web::get().to(h_favicon))
        .service(
            web::scope("/api")
                .route("/events", web::get().to(h_events))
                .route("/session", web::get().to(h_session))
                .route("/errors", web::get().to(h_errors))
                .route("/torrents", web::get().to(h_torrents))
                .route("/torrents", web::post().to(h_add))
                .route("/torrents/inspect", web::post().to(h_inspect))
                .route("/torrents/{hash}", web::delete().to(h_remove))
                .route("/torrents/{hash}/pause", web::post().to(h_pause))
                .route("/torrents/{hash}/resume", web::post().to(h_resume))
                .route("/torrents/{hash}/queue", web::post().to(h_queue))
                .route("/torrents/{hash}/reannounce", web::post().to(h_reannounce))
                .route("/torrents/{hash}/peers", web::get().to(h_peers))
                .route("/torrents/{hash}/magnet", web::get().to(h_magnet))
                .route("/torrents/{hash}/files", web::get().to(h_files))
                .route(
                    "/torrents/{hash}/files/{index}/stream",
                    web::get().to(h_stream),
                )
                .route(
                    "/torrents/{hash}/files/{index}/stream",
                    web::head().to(h_stream),
                )
                .route("/torrents/{hash}/files", web::post().to(h_set_file_priority))
                .route("/torrents/{hash}/trackers", web::get().to(h_trackers))
                .route("/torrents/{hash}/trackers", web::post().to(h_add_tracker))
                .route("/torrents/{hash}/trackers/edit", web::post().to(h_edit_tracker))
                .route("/torrents/{hash}/trackers/remove", web::post().to(h_remove_tracker))
                .route("/torrents/{hash}/tags", web::get().to(h_tags))
                .route("/torrents/{hash}/tags", web::post().to(h_set_tags))
                .route("/torrents/{hash}/limits", web::post().to(h_limits))
                .route("/speed/alt", web::post().to(h_alt_speed))
                .route("/plugins", web::get().to(h_plugins))
                // Before `/plugins/{name}`, or the literal is swallowed
                // by the parameter - actix matches in registration order.
                .route("/plugins/file-menu", web::get().to(h_plugin_file_menu))
                .route("/plugins/details/{hash}", web::get().to(h_plugin_details))
                .route("/plugins/install", web::post().to(h_plugin_install))
                .route("/plugins/update", web::post().to(h_plugin_update))
                .route("/plugins/{name}/enabled", web::post().to(h_plugin_enabled))
                .route("/plugins/{name}/shipped", web::post().to(h_plugin_shipped))
                .route("/plugins/{name}", web::get().to(h_plugin))
                .route("/plugins/{name}/event", web::post().to(h_plugin_event))
                .route("/search/engines", web::get().to(h_search_engines))
                .route("/search/download", web::post().to(h_search_download))
                .route("/search", web::post().to(h_search_start))
                .route("/search/{id}", web::get().to(h_search_get))
                .route("/search/{id}/stop", web::post().to(h_search_stop))
                .route("/torrents/{hash}/location", web::post().to(h_set_location))
                .route("/torrents/{hash}/rename", web::get().to(h_rename_info))
                .route("/torrents/{hash}/rename", web::post().to(h_rename))
                .route("/settings", web::get().to(h_settings))
                .route("/settings", web::post().to(h_set_setting))
                .route("/settings/apply", web::post().to(h_apply_settings))
                .route("/fs/roots", web::get().to(h_fs_roots))
                .route("/fs/list", web::get().to(h_fs_list))
                .route("/fs/free", web::get().to(h_fs_free))
                .route("/fs/mkdir", web::post().to(h_fs_mkdir)),
        )
}

// Actix's defaults are tuned for a public server; these are for a personal
// client, and every one of them is a cheap bound on a misbehaving or hostile
// peer.
//
// Constants, not settings. They were settings for one release and nobody has a
// reason to move them: a worker count and a handshake rate are not decisions a
// person using a torrent client makes, and offering them cost a field in
// Preferences, a row in the web drawer, a CLI flag and a description in 76
// languages each.

/// The slowloris guard. Actix's own default, restated so it is visible rather
/// than inherited silently.
const CLIENT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Actix defaults this to ZERO, i.e. disabled: a client that stops reading
/// mid-response would otherwise hold its worker slot indefinitely.
const CLIENT_DISCONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const KEEP_ALIVE: Duration = Duration::from_secs(30);
/// 25600 per worker by default. A handful of browser tabs need double digits;
/// this is the cheapest bound on connection flooding.
const MAX_CONNECTIONS: usize = 256;
/// TLS handshakes in flight. Handshakes are the expensive half, so this is what
/// stops a flood costing far more CPU than bandwidth.
const MAX_CONNECTION_RATE: usize = 64;
/// One per core by default. This serves one person, not a load test.
const WORKERS: usize = 2;
const SHUTDOWN_TIMEOUT_SECS: u64 = 5;

/// The HTTPS listener: the same app, the same bounds, and HTTP/1.1 only.
///
/// Built from actix's parts rather than with `HttpServer::bind_rustls_0_23`,
/// and the reason is HTTP/2. actix-web's TLS support switches on its `http2`
/// feature, which puts `h2` first in the ALPN list - so every browser spoke
/// HTTP/2, through h2 0.3, which carries a pre-authentication denial of
/// service (RUSTSEC-2026-0258) fixed only in h2 0.4. actix-http still requires
/// 0.3. Without the feature, h2 is not in the build at all: the protocol is
/// never offered, and the vulnerable code does not exist to be reached.
///
/// HTTP/1.1 costs nothing here. The interface is one person's remote; it
/// makes a handful of requests and holds one event stream, which is what
/// HTTP/1.1 keep-alive is for. Browsers pick it without being asked.
fn https_server<F, A>(
    addr: &str,
    config: rustls::ServerConfig,
    app: F,
) -> Result<actix_web::dev::Server>
where
    F: Fn() -> App<A> + Send + Clone + 'static,
    A: actix_web::dev::ServiceFactory<
            actix_web::dev::ServiceRequest,
            Config = (),
            Response = actix_web::dev::ServiceResponse,
            Error = actix_web::Error,
            InitError = (),
        > + 'static,
{
    use actix_service::{IntoServiceFactory, ServiceFactoryExt, map_config};

    // Global, exactly as `HttpServer::max_connection_rate` sets it.
    actix_tls::accept::max_concurrent_tls_connect(MAX_CONNECTION_RATE);

    let server = actix_server::Server::build()
        .workers(WORKERS)
        .max_concurrent_connections(MAX_CONNECTIONS)
        .shutdown_timeout(SHUTDOWN_TIMEOUT_SECS)
        .disable_signals()
        .bind("nanotorrent-web", addr, move || {
            let service = app()
                .into_factory()
                .map_err(|err: actix_web::Error| err.error_response());
            actix_http::HttpService::build()
                .keep_alive(KEEP_ALIVE)
                .client_request_timeout(CLIENT_REQUEST_TIMEOUT)
                .client_disconnect_timeout(CLIENT_DISCONNECT_TIMEOUT)
                .finish(map_config(service, |_| actix_web::dev::AppConfig::default()))
                .rustls_0_23(config.clone())
        })
        .with_context(|| format!("cannot bind the web interface to {addr} (TLS)"))?;
    Ok(server.run())
}

#[cfg(test)]
mod tests {
    /// A translation that says `</script>` does not end the script it is
    /// inlined into - the lang folder beside the program overrides the
    /// built-in strings, so the text is not ours to trust.
    #[test]
    fn a_translation_cannot_close_the_script() {
        let dir = std::env::temp_dir().join(format!("nt-webui-tr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("en-US.json"), r#"{ "state_error": "</script><script>alert(1)</script>" }"#).unwrap();
        let tr = crate::ui::translator::Translator::load(&dir, "en-US");
        let page = super::render_page(&tr);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!page.contains("</script><script>alert(1)"), "the translation broke out of the script");
        assert!(page.contains(r"\u003c/script>\u003cscript>alert(1)"), "the translation was dropped rather than escaped");
    }

    /// The tuning fields decide whether the server comes up at all, so the
    /// clamp is the thing under test: nothing typed into a preferences field
    /// may produce a listener that binds and then answers nothing.
    ///
    /// Migration defaults are checked in the same test on purpose - a default
    /// that disagrees with `Limits::default` would mean the Preferences
    /// fields show one thing on a fresh install and the server does another.
    #[test]
    fn advanced_clamps_and_defaults_match_the_migration() {
        use crate::core::configuration::Configuration;
        use crate::core::database::Database;
        use std::sync::Arc;

        let db = Arc::new(Database::open_in_memory().unwrap());
        db.migrate().unwrap();
        let cfg = Configuration::new(db.clone());

        assert_eq!(super::Limits::load(&cfg), super::Limits::default());

        // Zero is legitimate for the failure count and only for that: it is how
        // the lockout is switched off. Negative reaches the same floor rather
        // than wrapping to a huge usize.
        cfg.set("webui.auth_max_failures", &0i64);
        cfg.set("webui.auth_window", &-5i64);
        let adv = super::Limits::load(&cfg);
        assert_eq!(adv.max_failures, 0, "zero switches the lockout off");
        assert_eq!(adv.window, Duration::from_secs(1), "but a zero window would never trip");

        // Absurdly large is capped rather than accepted. A block nobody can
        // wait out is a way to lock yourself out of your own client.
        cfg.set("webui.auth_block", &10_000_000i64);
        assert_eq!(super::Limits::load(&cfg).block, Duration::from_secs(604_800));
    }

    /// The rows the page draws as they are: a folder (null index, its full
    /// path) above its files, each with its icon kind and connector.
    #[test]
    fn the_file_tree_reaches_the_page_ready_made() {
        let tree = super::tree_json(["Show/a.mkv", "Show/b.srt", "notes.txt"].into_iter());
        let rows = tree.as_array().unwrap();
        let brief: Vec<(serde_json::Value, u64, &str, &str)> = rows
            .iter()
            .map(|r| {
                (
                    r["index"].clone(),
                    r["depth"].as_u64().unwrap(),
                    r["name"].as_str().unwrap(),
                    r["kind"].as_str().unwrap_or("-"),
                )
            })
            .collect();
        use serde_json::json;
        assert_eq!(
            brief,
            vec![
                (json!(2), 0, "notes.txt", "document"),
                (json!(null), 0, "Show", "-"),
                (json!(0), 1, "a.mkv", "video"),
                (json!(1), 1, "b.srt", "subtitle"),
            ]
        );
        assert_eq!(rows[1]["path"], "Show");
        assert_eq!(rows[3]["last"], true);
    }

    /// The web remote shows a file list only if inspection returns the same
    /// thing the desktop dialog sees, in the same order - only_files indexes
    /// by that order, so a mismatch would untick the wrong file.
    #[test]
    fn inspect_reports_what_the_desktop_dialog_sees() {
        use super::{InspectRequest, OneOrMany};
        use base64::Engine as _;

        // Minimal single-file v1 metainfo, same shape ui::torrentfile tests use.
        let mut t = Vec::new();
        t.extend_from_slice(b"d4:infod6:lengthi4096e4:name13:Some.File.mkv");
        t.extend_from_slice(b"12:piece lengthi262144e6:pieces20:");
        t.extend_from_slice(&[0u8; 20]);
        t.extend_from_slice(b"ee");

        let encoded = base64::engine::general_purpose::STANDARD.encode(&t);
        let body = format!(r#"{{"torrent_file":"{encoded}"}}"#);

        // Single object and array must both parse, as with /add.
        assert!(matches!(
            serde_json::from_str::<OneOrMany<InspectRequest>>(&body).unwrap(),
            OneOrMany::One(_)
        ));
        let many: OneOrMany<InspectRequest> = serde_json::from_str(&format!("[{body},{body}]")).unwrap();
        let OneOrMany::Many(reqs) = many else {
            panic!("array should parse as Many");
        };
        assert_eq!(reqs.len(), 2);

        // And the bytes really do decode to what the desktop parser reports.
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&reqs[0].torrent_file)
            .unwrap();
        let parsed = crate::ui::torrentfile::parse(&decoded).unwrap();
        assert_eq!(parsed.name, "Some.File.mkv");
        assert_eq!(parsed.total_size, 4096);
        assert_eq!(
            parsed.files,
            vec![crate::ui::torrentfile::ParsedFile {
                index: 0,
                path: String::from("Some.File.mkv"),
                size: 4096,
                padding: false,
            }]
        );

        // Garbage must be rejected, not silently shown as an empty torrent.
        let junk = InspectRequest {
            torrent_file: base64::engine::general_purpose::STANDARD.encode(b"not a torrent"),
        };
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(junk.torrent_file.trim())
            .unwrap();
        assert!(crate::ui::torrentfile::parse(&bytes).is_err());
    }

    /// The untagged body must keep accepting the old single-object body
    /// while also taking an array - that back-compat is the whole reason it is
    /// untagged, and it is the kind of thing a serde attribute change breaks
    /// silently.
    #[test]
    fn add_body_takes_one_or_many() {
        use super::{AddRequest, OneOrMany, add_source};

        let one: OneOrMany<AddRequest> = serde_json::from_str(r#"{"magnet":"magnet:?xt=1"}"#).unwrap();
        assert!(matches!(one, OneOrMany::One(_)));

        let many: OneOrMany<AddRequest> =
            serde_json::from_str(r#"[{"magnet":"magnet:?xt=1"},{"magnet":"magnet:?xt=2"}]"#)
                .unwrap();
        let OneOrMany::Many(reqs) = many else {
            panic!("array should parse as Many");
        };
        assert_eq!(reqs.len(), 2);

        // `start` defaults to true whichever form it arrives in.
        assert!(reqs[0].start);

        // What the page sends when a file's priority was changed in the Add
        // dialog: string keys, inside the untagged body. This was a 400.
        let with_levels: OneOrMany<AddRequest> = serde_json::from_str(
            r#"{"magnet":"magnet:?xt=1","stop_condition":"None","file_priorities":{"0":3,"2":0}}"#,
        )
        .unwrap();
        let OneOrMany::One(req) = with_levels else { panic!("an object should parse as One") };
        assert_eq!(req.file_priorities.get("0"), Some(&3));

        // Validation is per entry, and rejects the same shapes it always has.
        let mut bad = match serde_json::from_str::<OneOrMany<AddRequest>>(r#"{"magnet":"http://x/y"}"#).unwrap() {
            OneOrMany::One(r) => *r,
            OneOrMany::Many(_) => unreachable!(),
        };
        assert!(add_source(&mut bad).is_err(), "http:// must not be fetched");

        let mut neither = match serde_json::from_str::<OneOrMany<AddRequest>>("{}").unwrap() {
            OneOrMany::One(r) => *r,
            OneOrMany::Many(_) => unreachable!(),
        };
        assert!(add_source(&mut neither).is_err(), "needs one source");

        let mut both = match serde_json::from_str::<OneOrMany<AddRequest>>(
            r#"{"magnet":"magnet:?xt=1","torrent_file":"ZA=="}"#,
        )
        .unwrap()
        {
            OneOrMany::One(r) => *r,
            OneOrMany::Many(_) => unreachable!(),
        };
        assert!(add_source(&mut both).is_err(), "both sources at once");
    }

    use super::*;

    #[test]
    fn loopback_is_not_treated_as_exposed() {
        let mut wc = WebConfig {
            enabled: true,
            bind_address: String::from("127.0.0.1"),
            port: 8443,
            username: String::from("u"),
            password_hash: String::new(),
            tls: TlsMode::Off,
            advanced: Limits::default(),
            qbittorrent_api: false,
        };
        assert!(!wc.is_exposed());
        wc.bind_address = String::from("::1");
        assert!(!wc.is_exposed());

        // 0.0.0.0 is the one that catches people out: it is every interface,
        // so plaintext there puts Basic auth on the LAN in clear text.
        wc.bind_address = String::from("0.0.0.0");
        assert!(wc.is_exposed());
        wc.bind_address = String::from("192.168.1.10");
        assert!(wc.is_exposed());
    }

    #[test]
    fn availability_never_serialises_as_negative_zero() {
        // Guards the "-0.00" the Win32 list still shows.
        let mut status = sample_status();
        status.availability = -0.0;
        assert_eq!(TorrentDto::from(status).availability, 0.0_f32);
        assert!(!TorrentDto::from(sample_status()).availability.is_sign_negative());
    }

    /// A zero-length file is legal in a torrent and used to underflow: the
    /// whole-file range was written `(0, file_len - 1)`, which panics on a
    /// debug build and wraps to 18 exabytes on a release one. `h_stream`
    /// relies on every range against one being refused here.
    #[test]
    fn an_empty_file_has_no_range_rather_than_a_huge_one() {
        use super::parse_range;

        for header in ["bytes=0-", "bytes=-1", "bytes=0-0"] {
            assert_eq!(parse_range(header, 0), None, "{header} against an empty file");
        }
    }

    /// A torrent filename reaches a header, where a control character
    /// turned the response into a 500 and a newline would split the header.
    #[test]
    fn a_filename_is_made_safe_for_a_header() {
        use super::safe_filename;

        // Header splitting. Without the newline gone, the value below would
        // end the header and start lines nobody here wrote.
        let hostile = "ep01.mkv\n#EXTINF:-1,pwned\nhttp://attacker.example/x";
        let safe = safe_filename(hostile);
        assert!(!safe.contains('\n'), "no newline survives: {safe:?}");
        assert!(!safe.contains('\r'));
        assert_eq!(safe.matches('_').count(), 2, "one per newline, nothing else");

        // The 500. These are legal in a torrent path and illegal in a header
        // value, and actix answers an illegal one with a server error.
        for bad in ['\u{1}', '\u{8}', '\u{b}', '\u{c}', '\u{1f}', '\u{7f}'] {
            let out = safe_filename(&format!("a{bad}b"));
            assert_eq!(out, "a_b", "control char {:#x} must go", bad as u32);
        }

        // Header quoting.
        assert_eq!(safe_filename(r#"a"b\c"#), "a_b_c");

        // Left alone: anything a real filename is made of. Non-ASCII is legal
        // in a header value as obs-text, and stripping it would mangle every
        // filename that is not English.
        for ok in ["Ubuntu 24.04.iso", "Сезон 1.mkv", "日本語.mp4", "a b (1) [x].bin"] {
            assert_eq!(safe_filename(ok), ok, "{ok} must survive untouched");
        }
    }

    /// `nosniff` used to be set by the page handler alone, so every API
    /// response - including the stream, which serves a stranger's bytes under
    /// a content type this server picked - went out without it.
    ///
    /// Through `init_service`, which builds the real middleware stack in
    /// process: no listener, no port, nothing left running.
    #[actix_web::test]
    async fn every_response_carries_nosniff_not_just_the_page() {
        use actix_web::{App, HttpResponse, middleware::DefaultHeaders, test, web};

        let app = test::init_service(
            App::new()
                .wrap(DefaultHeaders::new().add(("X-Content-Type-Options", "nosniff")))
                .route("/api/plain", web::get().to(|| async { HttpResponse::Ok().finish() }))
                // Stands in for the stream: a handler that sets its own content
                // type and its own headers, which is where a DefaultHeaders
                // that only applied "if absent" could have been fooled.
                .route(
                    "/api/stream",
                    web::get().to(|| async {
                        HttpResponse::Ok()
                            .content_type("video/x-matroska")
                            .insert_header(("Accept-Ranges", "bytes"))
                            .body("bytes")
                    }),
                ),
        )
        .await;

        for path in ["/api/plain", "/api/stream"] {
            let res = test::call_service(&app, test::TestRequest::get().uri(path).to_request()).await;
            assert_eq!(
                res.headers().get("X-Content-Type-Options").map(|v| v.to_str().unwrap()),
                Some("nosniff"),
                "{path} must carry it"
            );
        }
    }

    /// The peers and trackers endpoints serialise the session's own rows. Pin
    /// the JSON the page and plugins read, so a field added to the session
    /// type for the desktop UI cannot leak into it or rename it unnoticed.
    #[test]
    fn peer_and_tracker_rows_keep_their_json_shape() {
        use crate::bittorrent::session::{PeerEntry, TrackerRow, TrackerRowKind};
        let peer = PeerEntry {
            addr: String::from("1.2.3.4:6881"),
            state: String::from("live"),
            fetched_bytes: 5,
            pieces: 2,
            uploaded_bytes: 7,
            connection: String::from("utp"),
            client: String::from("qBittorrent/5.0.2"),
            progress: 0.5,
        };
        assert_eq!(
            serde_json::to_string(&peer).unwrap(),
            r#"{"addr":"1.2.3.4:6881","state":"live","fetched_bytes":5,"pieces":2,"uploaded_bytes":7,"connection":"utp","client":"qBittorrent/5.0.2","progress":0.5}"#
        );

        let row = |kind| TrackerRow {
            kind,
            label: String::from("l"),
            status: String::from("s"),
            seeders: Some(3),
            leechers: None,
            fails: 1,
            next_announce: Some(std::time::SystemTime::now()),
        };
        for (kind, name) in [
            (TrackerRowKind::Source, "source"),
            (TrackerRowKind::Tier, "tier"),
            (TrackerRowKind::Tracker, "tracker"),
        ] {
            assert_eq!(
                serde_json::to_string(&row(kind)).unwrap(),
                format!(
                    r#"{{"kind":"{name}","label":"l","status":"s","seeders":3,"leechers":null,"fails":1}}"#
                )
            );
        }
    }

    fn sample_status() -> TorrentStatus {
        TorrentStatus {
            added_on: chrono::Local::now(),
            availability: -0.0,
            info_hash: String::from("abc"),
            name: String::from("t"),
            state: State::Downloading,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod endpoint_tests;
#[cfg(test)]
mod page_tests;

#[cfg(test)]
mod stream_tests {
    use super::{parse_range, stream_content_type};

    /// 1000 bytes, so byte indices and the length never look interchangeable.
    const LEN: u64 = 1000;

    #[test]
    fn the_forms_players_actually_send() {
        // An opening probe: the first bytes, for the container header.
        assert_eq!(parse_range("bytes=0-1023", LEN), Some((0, 999)), "clamped to the file");
        assert_eq!(parse_range("bytes=0-99", LEN), Some((0, 99)));
        // A seek: from here to the end.
        assert_eq!(parse_range("bytes=500-", LEN), Some((500, 999)));
        // The MP4 index at the end of the file, which is why suffix ranges exist.
        assert_eq!(parse_range("bytes=-200", LEN), Some((800, 999)));
        assert_eq!(parse_range("bytes=-5000", LEN), Some((0, 999)), "longer than the file");
        // One byte, the degenerate case a few players use to test for ranges.
        assert_eq!(parse_range("bytes=999-999", LEN), Some((999, 999)));
        // Whitespace and casing of the unit are not worth rejecting over.
        assert_eq!(parse_range("  bytes=10-20  ", LEN), Some((10, 20)));
    }

    #[test]
    fn what_has_to_be_refused() {
        // Past the end: 416, not a clamp. A player asking beyond the file has
        // stale length information and should be told.
        assert_eq!(parse_range("bytes=1000-1001", LEN), None);
        assert_eq!(parse_range("bytes=1000-", LEN), None);
        // Backwards.
        assert_eq!(parse_range("bytes=300-200", LEN), None);
        // Multi-range needs a multipart reply, which nothing here writes.
        assert_eq!(parse_range("bytes=0-99,200-299", LEN), None);
        // Not bytes, not a range, not a number.
        assert_eq!(parse_range("items=0-99", LEN), None);
        assert_eq!(parse_range("bytes=abc-def", LEN), None);
        assert_eq!(parse_range("bytes=", LEN), None);
        assert_eq!(parse_range("bytes=-0", LEN), None);
        // A zero-length file has no satisfiable range at all.
        assert_eq!(parse_range("bytes=0-0", 0), None);
    }

    #[test]
    fn containers_browsers_judge_by_type() {
        assert_eq!(stream_content_type("Show.S01E01.mp4"), "video/mp4");
        assert_eq!(stream_content_type("Show.S01E01.MKV"), "video/x-matroska");
        assert_eq!(stream_content_type("clip.webm"), "video/webm");
        assert_eq!(stream_content_type("track.flac"), "audio/flac");
        assert_eq!(stream_content_type("subs.srt"), "application/x-subrip");
        // No extension, or one nobody streams.
        assert_eq!(stream_content_type("README"), "application/octet-stream");
        assert_eq!(stream_content_type("disk.iso"), "application/octet-stream");
        // A dot in a directory name must not be read as an extension.
        assert_eq!(stream_content_type("Show.S01.1080p.mkv"), "video/x-matroska");
    }
}

#[cfg(test)]
mod page_script {
    /// The page is one `<script>`, so a duplicate top-level `let`/`const` is a
    /// SyntaxError that takes the entire interface down - not one feature, all
    /// of them. That shipped once (`selected`, declared by both the add dialog
    /// and the toolbar), and a blank page is a bad way to find out.
    ///
    /// Only top-level declarations count, which here means column zero: every
    /// nested one in this file is indented.
    #[test]
    fn no_duplicate_top_level_declarations() {
        let html = include_str!("index.html");
        let script = html
            .split_once("<script>")
            .expect("the page has a script block")
            .1;

        let mut seen: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for (n, line) in script.lines().enumerate() {
            let Some(rest) = line
                .strip_prefix("let ")
                .or_else(|| line.strip_prefix("const "))
                .or_else(|| line.strip_prefix("var "))
            else {
                continue;
            };
            // `let a = 1, b = 2;` is one statement declaring two names.
            for part in rest.split(',') {
                let name = part
                    .split(['=', ';', ' ', ':'])
                    .next()
                    .unwrap_or("")
                    .trim();
                if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
                    continue;
                }
                if let Some(first) = seen.insert(name, n + 1) {
                    panic!(
                        "`{name}` is declared twice at the top level of index.html \
                         (lines {first} and {}) - that is a SyntaxError and blanks \
                         the whole page",
                        n + 1
                    );
                }
            }
        }
    }

    /// Every `{{key}}` the markup asks for has to exist in en-US, or it renders
    /// as an empty string and a control ends up with no label at all.
    #[test]
    fn every_template_key_is_translated() {
        let html = include_str!("index.html");
        let english: serde_json::Value = serde_json::from_str(
            crate::ui::translator::EMBEDDED_LANGS
                .iter()
                .find(|(l, _)| *l == crate::DEFAULT_LOCALE)
                .expect("en-US is embedded")
                .1,
        )
        .expect("en-US parses");

        // Both channels, via the same scan render_page substitutes with: a
        // `{{key}}` that en-US lacks renders empty, and a `T.key` it lacks is
        // silently humanised ("Confirm remove torrents" where a sentence
        // belongs), which is the quieter and therefore worse failure.
        let missing: Vec<&str> = super::template_keys(html)
            .into_iter()
            .filter(|k| english.get(k).is_none())
            .collect();
        assert!(
            missing.is_empty(),
            "index.html asks for keys en-US does not have: {missing:?}"
        );
    }
}
