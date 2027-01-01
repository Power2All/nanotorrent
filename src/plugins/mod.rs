// Plugin host: Rhai and Lua scripts that react to torrent lifecycle events and
// drive the session back.
//
// Two languages, one host API. Rhai is pure Rust and takes its limits as
// constructor arguments; Lua is the language people already know, run as a
// vendored Lua 5.4 inside a sandbox built by hand in `lua_host`. Either way a
// plugin is untrusted code on a machine whose whole job is ingesting files from
// strangers, so both get the same walls: only the functions its permissions
// grant, a budget per call, and nothing that reaches the filesystem. The
// functions themselves are written once, in `api`, and handed to each language
// by its adapter - a function added there exists in both.
//
// The host owns a dedicated OS thread. The engines and the compiled scripts
// never leave it, so nothing here needs to be Send, and a plugin that blocks or
// spins cannot stall the session, the UI or a web request.

mod api;
pub mod install;
mod lua_host;
pub mod libs;
mod rhai_host;
pub mod search;
pub mod strings;
pub mod ui;

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::bittorrent::session::{Session, SessionEvent};
use crate::core::configuration::Configuration;
use crate::core::environment::Environment;

/// Master switch. Off by default: a plugin is arbitrary code, so it takes a
/// deliberate act to enable one.
pub const ENABLED_KEY: &str = "plugins.enabled";

/// Plugins the user has switched off, comma-separated. Absent means on: the
/// deliberate act is `ENABLED_KEY` plus putting the file in the folder, so a
/// newly dropped-in script should not need a third one.
pub const DISABLED_KEY: &str = "plugins.disabled";

/// How often `on_tick` fires unless the plugin asks otherwise with
/// `tick_every`.
const TICK: Duration = Duration::from_secs(60);

/// How often torrent states are compared for `on_torrent_state` - and only
/// while some plugin defines it. The session has no state-change event of its
/// own, so this is a poll; five seconds is quick enough to notice a torrent
/// stalling into an error and slow enough to cost nothing.
const STATE_POLL: Duration = Duration::from_secs(5);

/// The file types the host loads, by extension.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Language {
    Rhai,
    Lua,
}

impl Language {
    fn of(path: &Path) -> Option<Language> {
        let ext = path.extension()?.to_str()?;
        [Language::Rhai, Language::Lua].into_iter().find(|l| ext.eq_ignore_ascii_case(l.ext()))
    }

    /// The extension, lowercase.
    fn ext(self) -> &'static str {
        match self {
            Language::Rhai => "rhai",
            Language::Lua => "lua",
        }
    }

    /// Compile without running: the error, if any. Rhai reads `file` from
    /// disk; Lua compiles `source` and only names its chunk after `name` -
    /// the installer checks a staged file that is named for where it will go.
    fn check(self, file: &Path, name: &Path, source: &str) -> Option<String> {
        match self {
            Language::Rhai => rhai_host::RhaiScript::check(file),
            Language::Lua => lua_host::LuaScript::check(name, source),
        }
    }
}

/// A compiled plugin, in whichever language it was written.
enum Script {
    // Boxed: an engine is several times the size of a Lua handle.
    Rhai(Box<rhai_host::RhaiScript>),
    Lua(lua_host::LuaScript),
}

/// One loaded script.
struct Plugin {
    name: String,
    script: Script,
    /// What it was granted - for the hooks that need a permission to be
    /// offered at all, such as `on_torrent_adding`.
    perms: BTreeSet<Permission>,
    /// Where `tick_every` leaves its request. Read after every handler, so a
    /// plugin can set its interval from `on_session_start`.
    tick_request: Rc<Cell<Option<Duration>>>,
    /// This plugin's tick interval, and when it is next due.
    every: Duration,
    next_tick: Instant,
}

impl Plugin {
    /// True when the script defines a handler with this name taking `params`
    /// arguments. Rhai matches the arity; Lua has none to match, so any global
    /// function by that name will do.
    fn handles(&self, func: &str, params: usize) -> bool {
        match &self.script {
            Script::Rhai(s) => s.handles(func, params),
            Script::Lua(s) => s.handles(func),
        }
    }
}

/// The running host's control channel, so a settings change can reach it.
///
/// A global rather than something threaded through the UI: Preferences already
/// knows the session, the configuration and the environment, and making it
/// carry a plugin-host handle as well would put the host into the signature of
/// everything that opens a dialog.
static CONTROL: std::sync::Mutex<Option<std::sync::mpsc::Sender<Wake>>> =
    std::sync::Mutex::new(None);

/// How long one handler may run before the watchdog gives up on it: two HTTP
/// timeouts, so a fetch that times out leaves room to handle the failure.
const STALL: Duration = Duration::from_secs(60);

/// `STALL`, or the shorter one a test asked for: the watchdog is tested by
/// letting it fire, and a minute per run is not a test anyone keeps.
fn stall() -> Duration {
    #[cfg(test)]
    if let ms @ 1.. = testing::STALL_MS.load(Ordering::SeqCst) {
        return Duration::from_millis(ms);
    }
    STALL
}

/// Shared by every test that starts a real plugin host, or that reads back
/// what it put in the process-wide registries a host clears when it starts,
/// reloads or stops (window surfaces, search engines) - or that moves `LIVE`,
/// which a running host takes as having been given up on.
#[cfg(test)]
pub(crate) mod testing {
    use std::sync::atomic::AtomicU64;
    use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

    static HOSTS: RwLock<()> = RwLock::new(());

    /// For a test whose registry entries a host must not clear under it.
    /// Taken by many at once.
    pub(crate) fn shared() -> RwLockReadGuard<'static, ()> {
        HOSTS.read().unwrap_or_else(|e| e.into_inner())
    }

    /// For a test that runs a host, or moves `LIVE`. Alone.
    pub(crate) fn exclusive() -> RwLockWriteGuard<'static, ()> {
        HOSTS.write().unwrap_or_else(|e| e.into_inner())
    }

    /// The watchdog's limit in milliseconds while a test wants it short; 0
    /// is `STALL`.
    pub(crate) static STALL_MS: AtomicU64 = AtomicU64::new(0);

    /// Whether a host is running, or starting.
    pub(crate) fn running() -> bool {
        super::CONTROL.lock().is_ok_and(|c| c.is_some())
    }

    /// A real plugin host on `session`, alone in the process, with plugins
    /// switched on - and switched off again, and waited for, when dropped, so
    /// a failing test does not leave a host behind for the next one.
    pub(crate) struct Host {
        pub(crate) session: Arc<Session>,
        pub(crate) cfg: Arc<Configuration>,
        pub(crate) env: Arc<Environment>,
        _alone: RwLockWriteGuard<'static, ()>,
    }

    impl Host {
        pub(crate) fn start(session: Arc<Session>, cfg: Arc<Configuration>, env: Arc<Environment>) -> Host {
            let alone = exclusive();
            assert!(!running(), "a host outlived its test");
            // From a clean slate: what earlier tests drew is not this host's.
            super::ui::clear_surfaces();
            super::search::clear();
            cfg.set(super::ENABLED_KEY, &true);
            super::reload(session.clone(), cfg.clone(), env.clone());
            Host { session, cfg, env, _alone: alone }
        }

        /// What Preferences does after a change: reload to match the settings.
        pub(crate) fn reload(&self) {
            super::reload(self.session.clone(), self.cfg.clone(), self.env.clone());
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            self.cfg.set(super::ENABLED_KEY, &false);
            self.reload();
            let until = Instant::now() + Duration::from_secs(30);
            while running() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            STALL_MS.store(0, Ordering::SeqCst);
            if !std::thread::panicking() {
                assert!(!running(), "the plugin host did not stop");
            }
        }
    }

    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use crate::bittorrent::session::Session;
    use crate::core::configuration::Configuration;
    use crate::core::environment::Environment;
}


/// Which host is the live one. A host the watchdog gave up on finds out here
/// at its next step, and leaves without touching what its replacement owns.
static LIVE: AtomicU64 = AtomicU64::new(0);

/// The handler running now - plugin, since when, on which host.
static BUSY: std::sync::Mutex<Option<(String, Instant, u64)>> = std::sync::Mutex::new(None);

thread_local! {
    /// The host this thread is, if it is one.
    static HOST: Cell<Option<u64>> = const { Cell::new(None) };
}

/// True on a host thread the watchdog has given up on. The Lua hook, Rhai's
/// progress callback and every host function check it, so a script that does
/// come back stops at its next step rather than carrying on beside its
/// replacement.
pub(super) fn abandoned() -> bool {
    HOST.get().is_some_and(|host| host != LIVE.load(Ordering::SeqCst))
}

/// Run one plugin's code where the watchdog can see it.
fn watched<T>(name: &str, f: impl FnOnce() -> T) -> T {
    let Some(host) = HOST.get() else { return f() };
    if let Ok(mut busy) = BUSY.lock() {
        *busy = Some((name.to_owned(), Instant::now(), host));
    }
    let out = f();
    if let Ok(mut busy) = BUSY.lock()
        && busy.as_ref().is_some_and(|b| b.2 == host)
    {
        *busy = None;
    }
    out
}

/// Give up on host `host` once one of its handlers has run past `STALL`:
/// switch that plugin off and start the others again on a fresh thread.
///
/// A thread cannot be killed, and Lua cannot be interrupted inside one C
/// call: a pattern that backtracks for an hour runs for that hour. So the stuck
/// thread is left to finish unseen, and acts on nothing when it does (see
/// `abandoned`). What it holds, up to 64 MB per Lua plugin, is freed only
/// then.
fn watchdog(host: u64, done: std::sync::mpsc::Receiver<()>, session: Arc<Session>, cfg: Arc<Configuration>, env: Arc<Environment>) {
    while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = done.recv_timeout(Duration::from_secs(1)) {
        let stuck = BUSY
            .lock()
            .ok()
            .and_then(|b| b.clone())
            .filter(|(_, since, h)| *h == host && since.elapsed() > stall());
        let Some((name, ..)) = stuck else { continue };
        if LIVE.compare_exchange(host, host + 1, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return;
        }
        set_enabled(&cfg, &name, false);
        session.set_adding_hook(None);
        search::set_sink(None);
        search::clear();
        ui::clear();
        if let Ok(mut slot) = CONTROL.lock() {
            *slot = None;
        }
        session.report(crate::bittorrent::session::SessionError::new(
            "error_plugin_stalled",
            [ui::display_name(&name), stall().as_secs().to_string()],
        ));
        reload(session, cfg, env);
        return;
    }
}

/// Start, stop or reload the plugin host to match the settings: at startup,
/// and on any change to them without restarting NanoTorrent.
///
/// Never fatal: a broken plugin folder must not stop a torrent client from
/// starting. Everything that goes wrong here is logged and skipped.
///
/// Reloading is deliberately "as if it had just started": the old set is
/// stopped, its surfaces are dropped, and the new set is compiled and started
/// fresh. A plugin therefore loses whatever it was keeping in its scope, which
/// is the same thing a restart would have done and is far easier to reason
/// about than trying to keep some plugins alive across the change.
pub fn reload(session: Arc<Session>, cfg: Arc<Configuration>, env: Arc<Environment>) {
    // The lock is released before `start`, which wants it too.
    let running = {
        let Ok(slot) = CONTROL.lock() else { return };
        slot.clone()
    };

    match (cfg.get_bool(ENABLED_KEY), running) {
        (true, Some(tx)) => {
            let _ = tx.send(Wake::Reload);
        }
        (true, None) => start(session, cfg, env),
        (false, Some(tx)) => {
            let _ = tx.send(Wake::Stop);
        }
        (false, None) => {}
    }
}

/// Start the host thread, unless one is already running.
///
/// Unlike before, this does NOT give up when there is nothing to load. The
/// host stays alive for as long as plugins are switched on, so that approving
/// or ticking a plugin later has somewhere to be delivered - otherwise the
/// first plugin someone approves would need a restart after all.
fn start(session: Arc<Session>, cfg: Arc<Configuration>, env: Arc<Environment>) {
    let Ok(mut slot) = CONTROL.lock() else { return };
    if slot.is_some() {
        return;
    }

    // Subscribe on the calling thread, before the host thread starts: an event
    // raised between spawn and the first recv would otherwise be lost.
    let rx = session.subscribe();

    // Session events, window clicks and settings changes arrive from three
    // places and the standard library cannot wait on three channels. One relay
    // folds the session into a single queue, which is also what makes the tick
    // deadline work: everything the loop can wake for comes from one place.
    let (wake_tx, wake_rx) = std::sync::mpsc::channel::<Wake>();
    {
        let tx = wake_tx.clone();
        ui::set_event_sink(move |origin, event| {
            let _ = tx.send(Wake::Ui(origin, event));
        });
    }

    {
        let tx = wake_tx.clone();
        search::set_sink(Some(Box::new(move |job| {
            let _ = tx.send(Wake::Search(job));
        })));
    }

    let relay_tx = wake_tx.clone();
    let relay = std::thread::Builder::new()
        .name("plugin-events".into())
        .spawn(move || {
            while let Ok(event) = rx.recv() {
                if relay_tx.send(Wake::Session(event)).is_err() {
                    return;
                }
            }
            // The session dropped its sender. Said explicitly because the UI
            // and the control channel hold clones of `wake_tx`, so the channel
            // never closes on its own and the loop would wait forever.
            let _ = relay_tx.send(Wake::Stop);
        });
    if let Err(err) = relay {
        tracing::error!("could not start the plugin event relay: {err}");
        return;
    }

    let dir = plugin_dir(&env);
    let adding_tx = wake_tx.clone();
    let host = LIVE.fetch_add(1, Ordering::SeqCst) + 1;
    // Dropped when the host returns, which is what ends its watchdog.
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let watch = (session.clone(), cfg.clone(), env.clone());
    match std::thread::Builder::new()
        .name("plugins".into())
        // Reserved, not committed: a Rhai value nested deep enough recurses
        // once per level when it is dropped, and at the default 2 MB that
        // was tens of thousands of levels - one plugin aborting the process.
        .stack_size(256 << 20)
        .spawn(move || {
            let _done = done_tx;
            HOST.set(Some(host));
            run(session, cfg, env, dir, wake_rx, adding_tx)
        }) {
        Ok(_) => *slot = Some(wake_tx),
        Err(err) => return tracing::error!("could not start the plugin host: {err}"),
    }
    let spawned = std::thread::Builder::new()
        .name("plugin-watchdog".into())
        .spawn(move || watchdog(host, done_rx, watch.0, watch.1, watch.2));
    if let Err(err) = spawned {
        tracing::error!("could not start the plugin watchdog: {err}");
    }
}

/// The plugin files that should be loaded right now: present on disk, and not
/// individually switched off.
///
/// Switched-off plugins never reach an engine at all - not compiled, not run -
/// so a disabled plugin cannot cost anything or fail.
fn enabled_scripts(dir: &Path, cfg: &Configuration) -> Vec<PathBuf> {
    let off = disabled(cfg);
    match discover(dir) {
        Ok(scripts) => scripts.into_iter().filter(|p| !off.contains(&stem(p))).collect(),
        Err(err) => {
            tracing::error!("could not read plugin folder {}: {err}", dir.display());
            Vec::new()
        }
    }
}

/// Where plugins live: `<app data>/plugins/*.rhai` and `*.lua`.
pub fn plugin_dir(env: &Environment) -> PathBuf {
    env.get_application_data_path().join("plugins")
}

/// What a plugin may reach.
///
/// Coarse on purpose. A list of sixteen function names is not a decision
/// anyone can meaningfully make; "may delete your downloaded files" is. Each
/// one gates a group of host functions in `api::host_functions`, and a function
/// whose permission was not granted is never registered - a script calling it
/// fails at the call site, so the failure is closed rather than silent.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Permission {
    /// torrents, torrent, files, peers, trackers, labels, free_space, ...
    Read,
    /// pause, resume, recheck, rename, ...
    Control,
    /// add_magnet, add_torrent_file
    Add,
    /// set_label, clear_label, create_label, delete_label
    Labels,
    /// move_storage, set_location, rename_folder
    Storage,
    /// remove - including deleting the downloaded files
    Remove,
    /// notify
    Notify,
    /// http_get, resolve_magnet, add_torrent_url
    ///
    /// The one that changes what the others mean: a plugin holding `read` and
    /// `network` together can send everything it can see to anyone. Nothing
    /// here can detect that combination being misused, which is why the
    /// approval prompt shows the whole set at once rather than one line at a
    /// time.
    Network,
    /// data_get, data_set, data_remove, data_keys
    Data,
    /// ui_window, ui_rows, ui_buttons, ui_input, ui_status, ui_show
    ///
    /// A window of its own, listed under View. Not a way to draw over the
    /// client: the shape is fixed - a list, a text field and some buttons -
    /// so a plugin cannot put up something that looks like NanoTorrent asking
    /// for a password.
    Ui,
    /// set_speed_limits, set_alt_speed_limits, set_alt_speed
    ///
    /// The one slice of the settings a plugin may write: the transfer limits,
    /// which the turtle button already lets anyone at the keyboard change.
    Speed,
    /// search_engine, search_results
    ///
    /// Offer a search engine in the Search window. On its own it reaches
    /// nothing - fetching a site's results also takes `network`.
    Search,
    /// run, open
    ///
    /// The one that is not like the others. Every permission above bounds what
    /// a script may do to the session; this one hands over the account. A
    /// program started by a plugin is a program started by the user: it can
    /// read their files, reach their network and outlive NanoTorrent, and no
    /// permission here constrains it once it is running.
    ///
    /// Granting it is a decision about the plugin's author, not about the
    /// plugin - which is why it sits last in `ALL`, reads last in the approval
    /// prompt, and is described as what it means rather than what it calls.
    Execute,
}

impl Permission {
    pub const ALL: [Permission; 13] = [
        Permission::Read,
        Permission::Control,
        Permission::Add,
        Permission::Labels,
        Permission::Storage,
        Permission::Remove,
        Permission::Notify,
        Permission::Network,
        Permission::Data,
        Permission::Ui,
        Permission::Speed,
        Permission::Search,
        // Last on purpose: the approval prompt lists these in order, and the
        // one that matters most should be the one still on screen when someone
        // reaches for the button.
        Permission::Execute,
    ];

    /// The word used in a script's header and in the stored grant.
    /// In declaration order, which is `ALL`'s order.
    pub fn tag(self) -> &'static str {
        const TAGS: [&str; 13] = [
            "read", "control", "add", "labels", "storage", "remove", "notify", "network", "data", "ui", "speed",
            "search", "execute",
        ];
        TAGS[self as usize]
    }

    pub fn parse(tag: &str) -> Option<Permission> {
        Permission::ALL
            .into_iter()
            .find(|p| p.tag().eq_ignore_ascii_case(tag.trim()))
    }

    /// i18n key for the one-line description shown next to the checkbox:
    /// `perm_` and the tag, for every permission.
    pub fn describe_key(self) -> String {
        format!("perm_{}", self.tag())
    }
}

/// What a script asks for, read from its header WITHOUT running it.
///
///     //! permissions: read, control, remove      (Rhai)
///     -- permissions: read, control, remove       (Lua)
///
/// Parsed from the source text rather than from the compiled script, because
/// evaluating a constant means executing the script - and the whole point is
/// to know what it wants before any of it runs. Only the leading comment block
/// is scanned, so a `permissions:` line further down (or inside a string)
/// cannot quietly widen the request.
///
/// Either comment style is read from either language: the header is not code,
/// and refusing a Lua file because its first line used `//` would only teach
/// people that the header is fragile.
///
/// No header means no permissions: a plugin that declares nothing gets `log`
/// and nothing else. Fail closed.
pub fn declared(source: &str) -> (BTreeSet<Permission>, Vec<String>) {
    let mut want = BTreeSet::new();
    let mut unknown = Vec::new();

    for (_, rest) in install::header_lines(source).filter(|(k, _)| *k == "permissions") {
        for tag in rest.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            match Permission::parse(tag) {
                Some(p) => {
                    want.insert(p);
                }
                // Surfaced rather than ignored: a typo silently dropping a
                // permission looks like the host is broken.
                None => unknown.push(tag.to_owned()),
            }
        }
    }
    (want, unknown)
}

/// What the user has approved, per plugin.
pub const GRANTS_KEY: &str = "plugins.grants";

fn grants(cfg: &Configuration) -> BTreeMap<String, BTreeSet<Permission>> {
    let raw = cfg.get_string(GRANTS_KEY).unwrap_or_default();
    let parsed: BTreeMap<String, Vec<String>> = serde_json::from_str(&raw).unwrap_or_default();
    parsed
        .into_iter()
        .map(|(name, tags)| {
            (
                name,
                tags.iter().filter_map(|t| Permission::parse(t)).collect(),
            )
        })
        .collect()
}

/// Record consent for exactly the set the script asks for today.
///
/// Stored as the set, not a flag: if the script is later edited to ask for
/// more, the stored grant no longer matches what it declares and consent is
/// needed again. Editing it to ask for *less* also re-prompts, which is the
/// harmless direction.
pub fn grant(cfg: &Configuration, name: &str, perms: &BTreeSet<Permission>) {
    edit_grants(cfg, |all| {
        all.insert(name.to_owned(), perms.clone());
    });
    set_held(cfg, name, false);
}

/// Withdraw consent, so the plugin is held until it is approved again.
pub fn revoke(cfg: &Configuration, name: &str) {
    edit_grants(cfg, |all| {
        all.remove(name);
    });
    set_held(cfg, name, false);
}

/// Plugins installed from the web interface and not yet approved here. Held
/// even when they ask for nothing: the person at this machine has not seen
/// them, and someone else chose them.
const HELD_KEY: &str = "plugins.held";

fn held(cfg: &Configuration) -> BTreeSet<String> {
    line_set(cfg.get_persistent(HELD_KEY))
}

/// Hold `name` until it is approved, or release it.
fn set_held(cfg: &Configuration, name: &str, on: bool) {
    let mut all = held(cfg);
    let changed = if on { all.insert(name.to_owned()) } else { all.remove(name) };
    if changed {
        cfg.set_persistent(HELD_KEY, &all.into_iter().collect::<Vec<_>>().join("\n"));
    }
}

/// Read the stored grants, change them, and write them back as tag lists.
fn edit_grants(cfg: &Configuration, edit: impl FnOnce(&mut BTreeMap<String, BTreeSet<Permission>>)) {
    let mut all = grants(cfg);
    edit(&mut all);
    let tags: BTreeMap<&str, Vec<&str>> = all
        .iter()
        .map(|(name, perms)| (name.as_str(), perms.iter().map(|p| p.tag()).collect()))
        .collect();
    cfg.set(GRANTS_KEY, &serde_json::to_string(&tags).unwrap_or_default());
}

/// Forget approvals for plugins that are no longer on disk.
///
/// Not housekeeping for its own sake. A grant is keyed by plugin name, so a
/// script that is approved, deleted, and later replaced by a DIFFERENT file
/// with the same name and the same declared permissions would inherit the old
/// consent and run without asking. Dropping the grant when the file goes
/// closes that.
///
/// ponytail: keyed by name, not by file, so swapping `x.rhai` for an `x.lua`
/// asking for the same set keeps the approval. Same folder, same name, same
/// permissions - the case above is a file nobody chose; this one is.
pub fn prune_grants(env: &Environment, cfg: &Configuration) {
    let present: BTreeSet<String> = discover(&plugin_dir(env))
        .unwrap_or_default()
        .iter()
        .map(|p| stem(p))
        .collect();

    for name in grants(cfg).into_keys().chain(held(cfg)) {
        if !present.contains(&name) {
            tracing::info!("plugin {name} is gone; forgetting its approval");
            revoke(cfg, &name);
        }
    }
}

/// Put the documented examples in the plugin folder, switched off - each one
/// once, so a deleted example stays deleted.
///
/// Switched off explicitly rather than relying on the master switch, so each
/// shows unticked in Preferences and stays that way if plugins are later
/// turned on.
pub fn seed_examples(dir: &Path, cfg: &Configuration) {
    let mut offered = seeded(cfg);

    // A folder that already exists was seeded by an older version, which only
    // ever wrote `example`. Recording that here is what stops this putting
    // back a file someone deliberately deleted before upgrading.
    if offered.is_empty() && dir.exists() {
        offered.insert(String::from("example"));
    }

    let pending: Vec<&Example> = EXAMPLES.iter().filter(|e| !offered.contains(e.name)).collect();
    if pending.is_empty() {
        return;
    }

    if let Err(err) = std::fs::create_dir_all(dir) {
        tracing::warn!("could not create {}: {err}", dir.display());
        return;
    }

    for example in pending {
        let path = dir.join(format!("{}.{}", example.name, example.extension));
        // Recorded as offered either way: a file already there is someone
        // else's, possibly edited, and must not be overwritten.
        offered.insert(example.name.to_owned());
        if path.exists() {
            continue;
        }
        match std::fs::write(&path, example.script) {
            Ok(()) => {
                set_enabled(cfg, example.name, false);
                tracing::info!("wrote the {} plugin to {} (switched off)", example.name, path.display());
            }
            Err(err) => {
                tracing::warn!("could not write {}: {err}", path.display());
                continue;
            }
        }

        // The strings. Written only when the script was: a catalogue beside
        // no script is litter, and `t()` falls back to its keys anyway if this
        // fails.
        let json = strings::catalogue_path(&path);
        if let Err(err) = std::fs::write(&json, example.catalogue) {
            tracing::warn!("could not write {}: {err}", json.display());
        }
    }

    cfg.set_persistent(
        SEEDED_KEY,
        &offered.into_iter().collect::<Vec<_>>().join("\n"),
    );
}

/// One shipped example: its name, its file type, the script, and the
/// translations that go beside it.
struct Example {
    name: &'static str,
    extension: &'static str,
    script: &'static str,
    catalogue: &'static str,
}

/// The examples this build ships, embedded so they travel with the binary
/// rather than needing the installer to place files.
///
/// One that only watches, one that does something with every subsystem the
/// host has - the second is the answer to "what can a plugin actually do?",
/// which the first does not really show - one that is a feature people ask for
/// rather than a demonstration, and one in Lua, so the second language has
/// something to copy too.
///
/// Then the search engine: one plugin that asks the indexes ticked under its
/// Configure - public torrent sites, as qBittorrent offers its own, and a
/// Torznab server.
///
/// All arrive switched OFF. `player` asks for `execute`, which nobody should
/// get by having installed NanoTorrent, and searching sites is the user's
/// choice.
///
/// Every one carries its translations. None of them has an English string
/// left inline, which is the example worth setting: a plugin that shows a
/// person any text at all should be translatable, and the way to do that is a
/// file next to the script.
const EXAMPLES: &[Example] = &[
    Example {
        name: "example",
        extension: "rhai",
        script: include_str!("../../docs/plugins/example.rhai"),
        catalogue: include_str!("../../docs/plugins/example_translations.json"),
    },
    Example {
        name: "rss",
        extension: "rhai",
        script: include_str!("../../docs/plugins/rss.rhai"),
        catalogue: include_str!("../../docs/plugins/rss_translations.json"),
    },
    Example {
        name: "player",
        extension: "rhai",
        script: include_str!("../../docs/plugins/player.rhai"),
        catalogue: include_str!("../../docs/plugins/player_translations.json"),
    },
    Example {
        name: "diskguard",
        extension: "lua",
        script: include_str!("../../docs/plugins/diskguard.lua"),
        catalogue: include_str!("../../docs/plugins/diskguard_translations.json"),
    },
    Example {
        name: "search",
        extension: "lua",
        script: include_str!("../../docs/plugins/search.lua"),
        catalogue: include_str!("../../docs/plugins/search_translations.json"),
    },
];

/// Which examples have already been offered, so a new one added in a later
/// version reaches people who already have a plugins folder - and so deleting
/// one keeps it deleted.
///
/// `persistent_object`, not a setting: `Configuration::set` is an UPDATE
/// against a row a migration created, and this needs to work on a profile
/// upgrading from a version that had no such row.
const SEEDED_KEY: &str = "plugins.seeded";

fn seeded(cfg: &Configuration) -> BTreeSet<String> {
    line_set(cfg.get_persistent(SEEDED_KEY))
}

/// The non-blank lines of a stored list, trimmed.
fn line_set(text: Option<String>) -> BTreeSet<String> {
    text.unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Permission tags, comma-joined, for a log line.
fn tags(perms: &BTreeSet<Permission>) -> String {
    if perms.is_empty() {
        return String::from("no permissions");
    }
    perms.iter().map(|p| p.tag()).collect::<Vec<_>>().join(", ")
}

/// A plugin's name: its file stem, which is what the host logs and the
/// Preferences tab lists.
fn stem(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// The plugins the user has switched off.
///
/// Newline-separated, not comma: a comma is legal in a filename on every
/// platform this runs on, and a plugin called `a,b` would otherwise be
/// impossible to switch off.
pub fn disabled(cfg: &Configuration) -> BTreeSet<String> {
    line_set(cfg.get_string(DISABLED_KEY))
}

/// Switch one plugin on or off.
///
/// Writes the setting only. Whoever changed it calls `reload` to make it so -
/// the CLI does not, because it runs before the host starts.
pub fn set_enabled(cfg: &Configuration, name: &str, on: bool) {
    let mut off = disabled(cfg);
    if on {
        off.remove(name);
    } else {
        off.insert(name.to_owned());
    }
    // BTreeSet, so the stored order is stable and the setting does not churn.
    cfg.set(DISABLED_KEY, &off.into_iter().collect::<Vec<_>>().join("\n"));
}

/// One plugin as the Preferences tab sees it.
pub struct PluginInfo {
    pub name: String,
    /// The user's switch, independent of whether it compiles. A broken plugin
    /// stays enabled and shows its error - switching itself off would hide the
    /// problem and lose the setting.
    pub enabled: bool,
    /// Why it will not run, if it will not. `None` means it compiled.
    pub error: Option<String>,
    /// What its header asks for.
    pub requested: BTreeSet<Permission>,
    /// True when it may run: it asks for nothing or the user approved
    /// exactly this set, and it is not held. A script edited to ask for
    /// something different lands back here as false.
    pub granted: bool,
    /// Permission words in the header that are not permissions.
    pub unknown: Vec<String>,
    /// Its `version:` header line.
    pub version: Option<String>,
    /// It is switched on beside the plugin that replaced it - see
    /// [`replaced_by_search`].
    pub replaced: bool,
    /// The version NanoTorrent carries of this plugin, when that is newer than
    /// the file's: offered, never put in its place unasked - the file may be
    /// one the user has changed.
    pub shipped: Option<String>,
}

/// The copy of `name` this build ships, as `(file name, script, catalogue)`,
/// if it ships one.
fn shipped(name: &str) -> Option<(String, &'static str, &'static str)> {
    EXAMPLES
        .iter()
        .find(|e| e.name == name)
        .map(|e| (format!("{}.{}", e.name, e.extension), e.script, e.catalogue))
}

/// Put the copy of `name` this build ships in place of the one in `dir`, with
/// its translations. What it may do is approved anew if it asks for more.
pub fn install_shipped(dir: &Path, name: &str) -> Result<String, String> {
    let (file, script, catalogue) = shipped(name).ok_or("NanoTorrent does not ship that plugin")?;
    install::install(dir, &file, script.as_bytes(), Some(catalogue.as_bytes()), true)
}

/// Whether plugin `name`, switched on or not, should be told to make way for
/// the search plugin. Only `torznab` ever is: shipped up to 0.5.0 and an index
/// of `search` since, it stays in a profile that had it, and the two on
/// together ask the same server twice.
pub fn replaced_by_search(name: &str, enabled: bool, search_on: bool) -> bool {
    name == "torznab" && enabled && search_on
}

/// Why a file is not loaded when another plugin already has its name. One
/// name is one plugin: grants, switches, stored data and windows are all
/// keyed by it, so two files sharing one would share all of those.
fn name_taken(name: &str) -> String {
    format!("another plugin is already called {name}; rename one of the two files")
}

/// Every plugin on disk, with its switch and whether it compiles.
///
/// Compile only - the top-level statements a plugin runs at load are NOT
/// executed here, because opening a settings dialog must not have side
/// effects. That catches the common case (a syntax error) but not a script
/// that compiles and then fails on its first line; the host logs that one.
pub fn scan(dir: &Path, cfg: &Configuration) -> Vec<PluginInfo> {
    let off = disabled(cfg);
    let approved = grants(cfg);
    let held = held(cfg);
    let mut seen = BTreeSet::new();

    let mut found: Vec<PluginInfo> = discover(dir)
        .unwrap_or_default()
        .iter()
        .map(|path| {
            let name = stem(path);
            let source = std::fs::read_to_string(path).unwrap_or_default();
            let (requested, unknown) = declared(&source);
            let error = if !seen.insert(name.clone()) {
                Some(name_taken(&name))
            } else {
                Language::of(path).and_then(|l| l.check(path, path, &source))
            };
            let version = install::header(&source, "version");
            let shipped = shipped(&name)
                .filter(|(file, _, _)| path.file_name().is_some_and(|f| f == file.as_str()))
                .and_then(|(_, script, _)| install::header(script, "version"))
                .filter(|ours| install::newer(ours, version.as_deref().unwrap_or_default()));
            PluginInfo {
                enabled: !off.contains(&name),
                error,
                version,
                shipped,
                granted: !held.contains(&name)
                    && (requested.is_empty() || approved.get(&name).is_some_and(|g| *g == requested)),
                requested,
                unknown,
                name,
                replaced: false,
            }
        })
        .collect();
    let search_on = found.iter().any(|p| p.name == "search" && p.enabled);
    for p in &mut found {
        p.replaced = replaced_by_search(&p.name, p.enabled, search_on);
    }
    found
}

/// Every `.rhai` and `.lua` file in the plugin folder, in a stable order.
///
/// A missing folder is not an error - it is the normal state for anyone who
/// has never written a plugin.
fn discover(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| Language::of(p).is_some())
        .collect();
    // Load order decides which plugin sees an event first; alphabetical is at
    // least predictable, where read_dir order is not. It also decides which of
    // two same-named files wins: `x.lua` sorts before `x.rhai`.
    found.sort();
    Ok(found)
}

/// The host thread: compile everything once, then dispatch events forever.
fn run(
    session: Arc<Session>,
    cfg: Arc<Configuration>,
    env: Arc<Environment>,
    dir: PathBuf,
    wake_rx: std::sync::mpsc::Receiver<Wake>,
    wake_tx: std::sync::mpsc::Sender<Wake>,
) {
    let make_api = |grant: &api::Grant| api::host_functions(&session, &cfg, grant);

    install::sweep(&dir);
    let mut plugins = load(make_api, &cfg, &enabled_scripts(&dir, &cfg));
    sync_adding_hook(&session, &plugins, &wake_tx);
    let mut tr = crate::load_translator(&env, &cfg);
    let mut states = StateWatch::default();
    tracing::info!("plugin host running with {} plugin(s)", plugins.len());

    call_all(&mut plugins, "on_session_start", &[]);

    // Deadlines rather than `recv_timeout`'s idle period: a busy session
    // delivers an event every few seconds, and a plain timeout would mean the
    // tick never fires on exactly the machines that have most to poll for.
    loop {
        // Given up on while a handler ran: everything below belongs to the
        // host that replaced this one now.
        if abandoned() {
            return;
        }
        let now = Instant::now();
        for plugin in plugins.iter_mut() {
            if now >= plugin.next_tick {
                plugin.next_tick = now + plugin.every;
                call(plugin, "on_tick", &[], false);
            }
        }
        if states.due(now, &plugins) {
            states.poll(&session, &mut plugins);
        }

        let wake_at = plugins
            .iter()
            .map(|p| p.next_tick)
            .chain(states.next)
            .min()
            .unwrap_or(now + TICK);
        match wake_rx.recv_timeout(wake_at.saturating_duration_since(Instant::now())) {
            Ok(Wake::Session(event)) => dispatch(&mut plugins, &tr, event),
            // The origin is in scope for the whole handler, which is what lets
            // `ui_show()` tell a click on this machine from one in a browser.
            Ok(Wake::Ui(origin, mut event)) => {
                // A file's name from a browser is whatever it sent; the
                // session says what that file is really called.
                if origin == ui::Origin::Web
                    && let ui::UiEvent::FileMenu { hash, index, name, .. } = &mut event
                {
                    *name = session
                        .files(hash)
                        .into_iter()
                        .find(|f| f.index as i64 == *index)
                        .map(|f| f.name)
                        .unwrap_or_default();
                }
                if admitted(&plugins, origin, &event) {
                    ui::with_origin(origin, || deliver_ui(&mut plugins, event));
                }
            }
            Ok(Wake::Adding(info, reply)) => drop(reply.send(decide_adding(&mut plugins, info))),
            Ok(Wake::Search(search::Job::Run(id))) => {
                // One engine per wake, then back in the queue: a slow site
                // must not hold up every other plugin's events until the last
                // engine is done.
                if run_search_engine(&mut plugins, id) {
                    let _ = wake_tx.send(Wake::Search(search::Job::Run(id)));
                }
            }
            Ok(Wake::Search(search::Job::Download { engine, link })) => {
                search_download(&mut plugins, &session, &cfg, &engine, &link);
            }
            // The settings changed. Stop what is running, forget what it drew,
            // and load whatever the configuration now says - the same sequence
            // a restart would have performed, without the restart.
            Ok(Wake::Reload) => {
                call_all(&mut plugins, "on_session_stop", &[]);
                ui::clear_surfaces();
                search::clear();
                plugins = load(make_api, &cfg, &enabled_scripts(&dir, &cfg));
                sync_adding_hook(&session, &plugins, &wake_tx);
                // The language is a setting, so a reload is also when it may
                // have changed.
                tr = crate::load_translator(&env, &cfg);
                states = StateWatch::default();
                tracing::info!("plugins reloaded: {} running", plugins.len());
                // A reload is not a tick: `load` starts every plugin's timer
                // from now, so none fires at a plugin that has been alive for a
                // millisecond.
                call_all(&mut plugins, "on_session_start", &[]);
            }
            Ok(Wake::Stop) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    // Adds stop waiting for a host that is going: one already queued is
    // answered "as it was" when its sender is dropped with this channel.
    session.set_adding_hook(None);
    search::set_sink(None);
    search::clear();

    // Best effort only: the process does not join this thread, so a shutdown
    // fast enough can cut the handler off. Documented as such rather than
    // plumbed into main's exit path - a plugin should not be saving anything it
    // cannot lose here.
    call_all(&mut plugins, "on_session_stop", &[]);
    if abandoned() {
        return;
    }

    // After the last handler, not before: a menu for a plugin nobody is
    // listening to is a dead click, and clearing first would let a plugin put
    // one back from `on_session_stop`.
    ui::clear();

    // Let a later "switch plugins back on" start a fresh host, rather than
    // sending to a thread that has gone.
    if let Ok(mut slot) = CONTROL.lock() {
        *slot = None;
    }
    tracing::info!("plugin host stopped");
}

/// What `on_torrent_state` compares against: each torrent's state at the last
/// poll.
#[derive(Default)]
struct StateWatch {
    /// `None` until the first poll, which records without reporting - a
    /// plugin starting up is not told every torrent "changed" into the state
    /// it was already in.
    last: Option<BTreeMap<String, String>>,
    /// When the next poll is due, while some plugin is listening.
    next: Option<Instant>,
}

impl StateWatch {
    /// Whether to poll now. Nobody listening means no poll at all, and no
    /// deadline to wake the thread for.
    fn due(&mut self, now: Instant, plugins: &[Plugin]) -> bool {
        if !plugins.iter().any(|p| p.perms.contains(&Permission::Read) && p.handles("on_torrent_state", 4)) {
            *self = StateWatch::default();
            return false;
        }
        match self.next {
            Some(at) if now < at => false,
            _ => {
                self.next = Some(now + STATE_POLL);
                true
            }
        }
    }

    fn poll(&mut self, session: &Session, plugins: &mut [Plugin]) {
        let now: BTreeMap<String, (String, String)> = session
            .torrents(&session.label_names())
            .into_iter()
            .map(|t| (t.info_hash.clone(), (t.name.clone(), format!("{:?}", t.state))))
            .collect();
        if let Some(last) = &self.last {
            for (hash, (name, state)) in &now {
                // A torrent that is new since the last poll was announced by
                // `on_torrent_added`; it has no "old" to report.
                if let Some(old) = last.get(hash).filter(|old| *old != state) {
                    call_readers(plugins, "on_torrent_state", &[json!(hash), json!(name), json!(old), json!(state)]);
                }
            }
        }
        self.last = Some(now.into_iter().map(|(hash, (_, state))| (hash, state)).collect());
    }
}

/// Compile each script and run its top level once, so it can set up state.
///
/// A script that fails to compile is dropped with a log line rather than
/// taking the host down with it.
fn load(make_api: impl Fn(&api::Grant) -> Vec<api::HostFn>, cfg: &Configuration, scripts: &[PathBuf]) -> Vec<Plugin> {
    let mut loaded = Vec::new();
    let mut seen = BTreeSet::new();
    let approved = grants(cfg);
    let held = held(cfg);

    for path in scripts {
        let name = stem(path);
        let Some(language) = Language::of(path) else { continue };
        if !seen.insert(name.clone()) {
            tracing::error!("plugin {}: {}", path.display(), name_taken(&name));
            continue;
        }

        // Read before anything is compiled or run: what a script asks for has
        // to be known before any of it executes.
        let source = match std::fs::read_to_string(path) {
            Ok(src) => src,
            Err(err) => {
                tracing::error!("plugin {name}: cannot read: {err}");
                continue;
            }
        };
        let (wants, unknown) = declared(&source);
        for tag in &unknown {
            tracing::warn!("plugin {name}: unknown permission {tag:?}, ignored");
        }

        // Consent is to a specific set. A script edited to ask for more (or
        // less) no longer matches what was approved, and waits again.
        match approved.get(&name) {
            _ if held.contains(&name) => {
                tracing::warn!("plugin {name} was installed from the web interface and is waiting for approval");
                continue;
            }
            // Nothing to consent to: with no permissions the only host
            // functions it has are `log` and friends. Prompting for that would
            // train people to click through the prompts that matter.
            _ if wants.is_empty() => {}
            Some(granted) if *granted == wants => {}
            _ => {
                tracing::warn!(
                    "plugin {name} is waiting for approval of: {}",
                    tags(&wants)
                );
                continue;
            }
        }

        // Said once, at load, rather than on every silently-ignored call: a
        // plugin written for the desktop is not broken on a headless server,
        // it just has nowhere to draw.
        //
        // Decided at startup, not "has a window appeared yet": the host
        // starts before the UI does, so asking at this moment would report no
        // UI on every desktop run too.
        if wants.contains(&Permission::Ui) && crate::headless() {
            tracing::info!("plugin {name} asks for a window, but this run has none");
        }

        // A plugin with no `.json` beside it gets an empty catalogue and `t()`
        // answers with its keys - see `strings`.
        let grant = api::Grant {
            name: name.clone(),
            perms: wants.clone(),
            strings: strings::Strings::load(path, Arc::new(cfg.clone())),
            tick: Rc::new(Cell::new(None)),
        };
        let fns = make_api(&grant);
        let script = watched(&name, || match language {
            Language::Rhai => rhai_host::RhaiScript::load(path, &fns).map(|s| Script::Rhai(Box::new(s))),
            Language::Lua => lua_host::LuaScript::load(path, &source, &fns).map(Script::Lua),
        });
        let script = match script {
            Ok(script) => script,
            Err(err) => {
                tracing::error!("plugin {name}: {err}");
                continue;
            }
        };

        tracing::info!("loaded plugin {name} with: {}", tags(&wants));
        let mut plugin = Plugin {
            name,
            script,
            perms: wants,
            tick_request: grant.tick,
            every: TICK,
            next_tick: Instant::now() + TICK,
        };
        // The top level may already have called `tick_every`.
        take_tick_request(&mut plugin);
        loaded.push(plugin);
    }

    loaded
}

/// Everything the host loop can wake up for.
enum Wake {
    Session(SessionEvent),
    Ui(ui::Origin, ui::UiEvent),
    /// The plugin settings changed: load whatever they now say.
    Reload,
    /// End the host: plugins were switched off, or the session is gone. The
    /// latter is sent by the relay rather than inferred from a closed channel
    /// - see the comment where it is sent.
    Stop,
    /// A torrent is about to be added: what the plugins with
    /// `on_torrent_adding` make of it goes back through the reply.
    Adding(Value, crate::bittorrent::session::AddingReply),
    /// Run the next engine of a search, or hand a result to its engine.
    Search(search::Job),
}

/// Run the next engine search `id` is waiting on. True when there may be
/// another one after it.
fn run_search_engine(plugins: &mut [Plugin], id: u64) -> bool {
    let Some((engine, query, category)) = search::next_for(id) else {
        return false;
    };
    if let Some(plugin) = plugins.iter_mut().find(|p| p.name == engine.plugin) {
        let mut args = vec![json!(query), json!(category)];
        // One of several the plugin offers: it needs to know which.
        if !engine.name.is_empty() {
            args.push(json!(engine.name));
        }
        search::as_current(id, &engine.id, || call(plugin, "on_search", &args, false));
    }
    search::finished(id, &engine.id);
    true
}

/// A search result was picked. The engine that found it may know better how
/// to fetch it (a login, a cookie, a page to scrape the link from) and says
/// so by defining `on_search_download(link)`; otherwise it is added like any
/// link, magnet or .torrent URL.
fn search_download(plugins: &mut [Plugin], session: &Arc<Session>, cfg: &Configuration, engine: &str, link: &str) {
    if let Some(plugin) = plugins.iter_mut().find(|p| p.name == engine && p.handles("on_search_download", 1)) {
        call(plugin, "on_search_download", &[json!(link)], false);
        return;
    }
    let client = match crate::core::http::client(cfg) {
        Ok(client) => client,
        Err(err) => return tracing::error!("search: no HTTP client to fetch {link} with: {err}"),
    };
    // The fetch blocks, and this thread is every plugin's - and the one
    // adds wait on for `on_torrent_adding`. A thread of its own instead.
    let (session, link) = (session.clone(), link.to_owned());
    let spawned = std::thread::Builder::new().name("plugin-search-add".into()).spawn(move || {
        api::add_url(&session.handle(), &client, &session, &link, api::AddOptions::default());
    });
    if let Err(err) = spawned {
        tracing::error!("search: could not start the download: {err}");
    }
}

/// Whether a plugin gets asked about adds: it has the handler, and the `add`
/// permission - deciding where a torrent goes is adding it.
fn wants_adding(plugin: &Plugin) -> bool {
    plugin.perms.contains(&Permission::Add) && plugin.handles("on_torrent_adding", 1)
}

/// Have the session ask before each add while some plugin wants to be asked,
/// and not otherwise - an add nobody wants a say in should not wait on this
/// thread.
fn sync_adding_hook(session: &Arc<Session>, plugins: &[Plugin], tx: &std::sync::mpsc::Sender<Wake>) {
    if !plugins.iter().any(wants_adding) {
        session.set_adding_hook(None);
        return;
    }
    let tx = tx.clone();
    session.set_adding_hook(Some(Arc::new(move |info, reply| {
        // A host that has stopped drops the message, and the reply with it:
        // the add then goes ahead as it was, on its timeout.
        let _ = tx.send(Wake::Adding(info, reply));
    })));
}

/// Ask every plugin that wants to be asked about a torrent being added, in
/// load order, each seeing the torrent as the ones before it left it.
///
/// A handler answers with nothing (no change), `false` (refuse it), or a map
/// of `reject` (true, or the reason), `save_path`, `label` and `paused`.
fn decide_adding(plugins: &mut [Plugin], mut info: Value) -> crate::bittorrent::session::AddingDecision {
    let mut decision = crate::bittorrent::session::AddingDecision::default();
    for plugin in plugins.iter_mut().filter(|p| wants_adding(p)) {
        let answer = call(plugin, "on_torrent_adding", std::slice::from_ref(&info), true);
        let refused_by = || ui::display_name(&plugin.name);
        let map = match answer {
            Some(Value::Bool(false)) => {
                decision.reject = Some(refused_by());
                return decision;
            }
            Some(Value::Object(map)) => map,
            _ => continue,
        };
        match map.get("reject") {
            Some(Value::Bool(true)) => decision.reject = Some(refused_by()),
            Some(Value::String(reason)) if !reason.trim().is_empty() => {
                decision.reject = Some(format!("{}: {}", refused_by(), reason.trim()));
            }
            _ => {}
        }
        if decision.reject.is_some() {
            return decision;
        }
        if let Some(Value::String(path)) = map.get("save_path") {
            decision.save_path = Some(path.clone());
            info["save_path"] = json!(path);
        }
        if let Some(Value::String(label)) = map.get("label") {
            decision.label = Some(label.clone());
            info["label"] = json!(label);
        }
        if let Some(Value::Bool(paused)) = map.get("paused") {
            decision.paused = Some(*paused);
            info["paused"] = json!(paused);
        }
    }
    decision
}

/// Hand a window click to the plugin that drew the window, and only that one.
///
/// Addressed by name rather than broadcast: two plugins with a `on_ui_row`
/// handler must not both see a click on one of them.
/// Whether this event may reach its plugin at all.
///
/// A form's values only for the form that is open - not one a request made up
/// for a form the plugin may never have shown. And from a browser, no text
/// into a plugin that can start programs: its settings form and its input
/// field are where the program and its arguments come from (`player.rhai`'s
/// custom player is one), so the web password would otherwise choose what
/// `execute` runs. Its menu items and buttons still work from the browser.
fn admitted(plugins: &[Plugin], origin: ui::Origin, event: &ui::UiEvent) -> bool {
    use ui::UiEvent::{Button, Configure, Form};
    if let Form { plugin, id, .. } = event
        && ui::snapshot(plugin).is_none_or(|u| u.form_id.is_empty() || u.form_id != *id)
    {
        tracing::warn!("plugin {plugin}: values for form {id:?}, which is not open, were ignored");
        return false;
    }
    let texted = match event {
        Form { plugin, .. } | Configure { plugin } => Some(plugin),
        Button { plugin, input, .. } if !input.is_empty() => Some(plugin),
        _ => None,
    };
    if origin == ui::Origin::Web
        && let Some(name) = texted
        && plugins.iter().any(|p| p.name == *name && p.perms.contains(&Permission::Execute))
    {
        tracing::warn!("plugin {name} can start programs; its settings and text input are not taken from the web interface");
        return false;
    }
    // Nor an id it never drew: from a browser, a plugin that starts programs
    // is only told of a row, a button or a menu item it is showing, so an id
    // cannot be text typed into it by another route.
    if origin == ui::Origin::Web
        && let Some((name, id)) = clicked_id(event)
        && plugins.iter().any(|p| p.name == *name && p.perms.contains(&Permission::Execute))
        && !ui::snapshot(name).is_some_and(|u| drawn(&u, event, id))
    {
        tracing::warn!("plugin {name}: {id:?} is not something it shows; ignored from the web interface");
        return false;
    }
    true
}

/// The plugin and the id a click names, for the events that carry one.
fn clicked_id(event: &ui::UiEvent) -> Option<(&String, &String)> {
    use ui::UiEvent::{Button, FileMenu, Group, Menu, Row, TorrentMenu};
    match event {
        Row { plugin, id } | Group { plugin, id } | Button { plugin, id, .. } | Menu { plugin, id }
        | FileMenu { plugin, id, .. } | TorrentMenu { plugin, id, .. } => Some((plugin, id)),
        _ => None,
    }
}

/// Is `id` one the plugin's window or menus are showing, for this kind of event?
fn drawn(u: &ui::PluginUi, event: &ui::UiEvent, id: &str) -> bool {
    use ui::UiEvent::{Button, FileMenu, Group, Menu, Row, TorrentMenu};
    let pair = |items: &[(String, String)]| items.iter().any(|(i, _)| i == id);
    match event {
        Row { .. } => u.rows.iter().any(|r| r.id == id),
        Group { .. } => u.groups.iter().any(|r| r.id == id),
        Button { .. } => pair(&u.buttons),
        Menu { .. } => pair(&u.menu_items),
        FileMenu { .. } => pair(&u.file_menu),
        TorrentMenu { .. } => pair(&u.torrent_menu),
        _ => true,
    }
}

fn deliver_ui(plugins: &mut [Plugin], event: ui::UiEvent) {
    let (name, func, args): (String, &str, Vec<Value>) = match event {
        ui::UiEvent::Row { plugin, id } => (plugin, "on_ui_row", vec![json!(id)]),
        ui::UiEvent::Group { plugin, id } => (plugin, "on_ui_group", vec![json!(id)]),
        ui::UiEvent::Button { plugin, id, input } => (plugin, "on_ui_button", vec![json!(id), json!(input)]),
        ui::UiEvent::Menu { plugin, id } => (plugin, "on_ui_menu", vec![json!(id)]),
        ui::UiEvent::FileMenu {
            plugin,
            id,
            hash,
            index,
            name,
        } => (
            plugin,
            "on_file_menu",
            vec![json!(id), json!(hash), json!(index), json!(name)],
        ),
        ui::UiEvent::FormCancelled { plugin, id } => (plugin, "on_ui_form_cancel", vec![json!(id)]),
        ui::UiEvent::Configure { plugin } => (plugin, "on_ui_configure", Vec::new()),
        ui::UiEvent::Opened { plugin } => (plugin, "on_ui_open", Vec::new()),
        ui::UiEvent::TorrentMenu { plugin, id, hashes } => (plugin, "on_torrent_menu", vec![json!(id), json!(hashes)]),
        ui::UiEvent::Details { plugin, hash } => (plugin, "on_details", vec![json!(hash)]),
        ui::UiEvent::Form { plugin, id, values } => {
            let map: serde_json::Map<String, Value> = values.into_iter().map(|(k, v)| (k, Value::String(v))).collect();
            (plugin, "on_ui_form", vec![json!(id), Value::Object(map)])
        }
        ui::UiEvent::FormConfigure { plugin, id, field, values } => {
            let map: serde_json::Map<String, Value> = values.into_iter().map(|(k, v)| (k, Value::String(v))).collect();
            (plugin, "on_ui_form_configure", vec![json!(id), json!(field), Value::Object(map)])
        }
    };

    if let Some(plugin) = plugins.iter_mut().find(|p| p.name == name) {
        call(plugin, func, &args, false);
    }
}

/// Map an event onto the handler name and arguments a script would define.
fn dispatch(plugins: &mut [Plugin], tr: &crate::ui::translator::Translator, event: SessionEvent) {
    let (func, args) = match event {
        SessionEvent::TorrentAdded { hash, name } => ("on_torrent_added", vec![json!(hash), json!(name)]),
        SessionEvent::TorrentCompleted { hash, name } => ("on_torrent_completed", vec![json!(hash), json!(name)]),
        SessionEvent::TorrentRemoved { hash, name } => ("on_torrent_removed", vec![json!(hash), json!(name)]),
        // Something already held, added again - from a feed that republished
        // it, a magnet clicked twice. Its own hook rather than `added`, which
        // would have a plugin count the same torrent twice.
        SessionEvent::TorrentDuplicate { hash, name } => ("on_torrent_duplicate", vec![json!(hash), json!(name)]),
        SessionEvent::Error(err) => ("on_error", vec![json!(err.text(tr))]),
    };
    call_readers(plugins, func, &args);
}

/// Call a handler that tells of the user's torrents - their hashes, names,
/// states, the errors about them - on the plugins allowed to see torrents.
/// Without `read` a plugin was handed every added torrent's name anyway,
/// and one with only `network` could send them on unasked.
fn call_readers(plugins: &mut [Plugin], func: &str, args: &[Value]) {
    for plugin in plugins.iter_mut().filter(|p| p.perms.contains(&Permission::Read)) {
        call(plugin, func, args, false);
    }
}

/// Call one handler on every plugin that defines it.
///
/// Errors are logged per plugin and never propagate: one broken script must
/// not stop the next one from seeing the event.
fn call_all(plugins: &mut [Plugin], func: &str, args: &[Value]) {
    for plugin in plugins.iter_mut() {
        call(plugin, func, args, false);
    }
}

/// Call `func` on one plugin if it defines it for this many arguments, and
/// report a failure rather than propagate it. With `want_answer`, hands back
/// what the handler returned - for the hooks whose answer is the point.
/// `None` when it has no such handler, it failed, or no answer was wanted.
fn call(plugin: &mut Plugin, func: &str, args: &[Value], want_answer: bool) -> Option<Value> {
    if abandoned() || !plugin.handles(func, args.len()) {
        return None;
    }
    let result = watched(&plugin.name, || match (&mut plugin.script, want_answer) {
        (Script::Rhai(s), true) => s.eval(func, args),
        (Script::Lua(s), true) => s.eval(func, args),
        (Script::Rhai(s), false) => s.call(func, args).map(|()| Value::Null),
        (Script::Lua(s), false) => s.call(func, args).map(|()| Value::Null),
    });
    if abandoned() {
        return None;
    }
    take_tick_request(plugin);
    match result {
        Ok(answer) => want_answer.then_some(answer),
        Err(err) => {
            tracing::error!("plugin {}: {func} failed: {err}", plugin.name);
            // A plugin whose `on_tick` dies every minute would otherwise sit
            // there looking busy - the window is where someone is looking.
            ui::report_failure(&plugin.name, func, &err);
            None
        }
    }
}

/// Apply a `tick_every` the plugin made since the last look: the new interval
/// counts from now, so shortening it takes effect at once rather than after
/// whatever was left of the old one.
fn take_tick_request(plugin: &mut Plugin) {
    if let Some(every) = plugin.tick_request.take() {
        plugin.every = every.max(api::TICK_MIN);
        plugin.next_tick = Instant::now() + plugin.every;
    }
}

#[cfg(test)]
#[path = "every_function_tests.rs"]
mod every_function_tests;
#[cfg(test)]
#[path = "host_tests.rs"]
mod host_tests;
#[cfg(test)]
#[path = "search_sites_tests.rs"]
mod search_sites_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use rhai::{Engine, Scope};
    use std::sync::Mutex;

    /// A scratch plugin folder holding the given `(name, source)` scripts,
    /// deleted when the test is done with it.
    fn folder(tag: &str, scripts: &[(&str, &str)]) -> crate::bittorrent::ScratchDir {
        let dir = crate::bittorrent::ScratchDir::new(&format!("plugins-{tag}"));
        for (name, source) in scripts {
            std::fs::write(dir.join(name), source).unwrap();
        }
        dir
    }

    /// A host API of one function, `record`, that writes down what a script
    /// asked it to instead of touching a real session. The dispatch machinery
    /// is what is under test here, not the API surface - and because it is a
    /// `HostFn`, the same recorder serves both languages.
    fn recording(log: Arc<Mutex<Vec<String>>>) -> Vec<api::HostFn> {
        vec![api::HostFn::new("record", 1..=1, move |a| {
            log.lock().unwrap().push(a.text(0)?);
            Ok(Value::Null)
        })]
    }

    /// A plugin compiled from source without running its top level, for the
    /// tests that only ask which handlers a script defines.
    fn compiled(name: &str, script: Script) -> Plugin {
        Plugin {
            name: name.into(),
            script,
            perms: Permission::ALL.into_iter().collect(),
            tick_request: Rc::new(Cell::new(None)),
            every: TICK,
            next_tick: Instant::now() + TICK,
        }
    }

    /// A host the watchdog gave up on stops at its next step, in either
    /// language, instead of running on to its budget - minutes, for a loop
    /// that waits on the network - beside the host that replaced it.
    #[test]
    fn a_host_given_up_on_stops_at_its_next_step() {
        let _hosts = testing::exclusive();
        for (file, source) in [
            ("spin.lua", "function on_tick() while true do nap() end end"),
            ("spin.rhai", "fn on_tick() { loop { nap(); } }"),
        ] {
            let dir = folder(&format!("abandoned-{file}"), &[(file, source)]);
            let path = dir.join(file);
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            let host = std::thread::spawn(move || {
                HOST.set(Some(LIVE.load(Ordering::SeqCst)));
                let nap = move |_: &api::Grant| {
                    let tx = tx.clone();
                    vec![api::HostFn::new("nap", 0..=0, move |_| {
                        let _ = tx.send(());
                        std::thread::sleep(Duration::from_millis(5));
                        Ok(Value::Null)
                    })]
                };
                let mut plugins = load(nap, &test_cfg(), &[path]);
                assert_eq!(plugins.len(), 1, "{file}");
                call(&mut plugins[0], "on_tick", &[], false);
            });
            rx.recv().unwrap();
            let given_up = Instant::now();
            LIVE.fetch_add(1, Ordering::SeqCst);
            host.join().unwrap();
            assert!(given_up.elapsed() < Duration::from_secs(5), "{file} ran on for {:?}", given_up.elapsed());
        }
    }

    /// A browser cannot type into a plugin that starts programs, and nobody
    /// can fill in a form that is not open; clicks still get through.
    #[test]
    fn the_web_does_not_choose_what_execute_runs() {
        let _hosts = testing::shared();
        use ui::{Origin, UiEvent};
        let script = || Script::Rhai(Box::new(rhai_host::RhaiScript::compile_only("").unwrap()));
        let mut runner = compiled("web-runner", script());
        runner.perms = BTreeSet::from([Permission::Ui, Permission::Execute]);
        let mut plain = compiled("web-plain", script());
        plain.perms = BTreeSet::from([Permission::Ui]);
        let plugins = vec![runner, plain];
        let form = |plugin: &str, id: &str| UiEvent::Form { plugin: plugin.into(), id: id.into(), values: vec![("program".into(), "/bin/sh".into())] };
        let button = |plugin: &str, input: &str| UiEvent::Button { plugin: plugin.into(), id: "go".into(), input: input.into() };
        for name in ["web-runner", "web-plain"] {
            ui::update(name, |u| {
                u.form_id = String::from("settings");
                u.menu_items = vec![("play".into(), "Play".into())];
                u.buttons = vec![("go".into(), "Go".into())];
            });
        }

        for (i, (origin, event, admitted_)) in [
            (Origin::Web, form("web-runner", "settings"), false),
            (Origin::Web, UiEvent::Configure { plugin: "web-runner".into() }, false),
            (Origin::Web, button("web-runner", "rm -rf ~"), false),
            (Origin::Web, button("web-runner", ""), true),
            (Origin::Web, UiEvent::Menu { plugin: "web-runner".into(), id: "play".into() }, true),
            // An id the plugin is not showing, from a browser.
            (Origin::Web, UiEvent::Menu { plugin: "web-runner".into(), id: "rm -rf ~".into() }, false),
            (Origin::Web, UiEvent::Row { plugin: "web-runner".into(), id: "/etc/passwd".into() }, false),
            (Origin::Desktop, UiEvent::Row { plugin: "web-runner".into(), id: "anything".into() }, true),
            (Origin::Web, UiEvent::Row { plugin: "web-plain".into(), id: "anything".into() }, true),
            (Origin::Desktop, form("web-runner", "settings"), true),
            (Origin::Web, form("web-plain", "settings"), true),
            (Origin::Web, form("web-plain", "other"), false),
            (Origin::Desktop, form("web-plain", "other"), false),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(admitted(&plugins, origin, &event), admitted_, "case {i}, from {origin:?}");
        }
        for name in ["web-runner", "web-plain"] {
            ui::update(name, |u| u.form_id.clear());
        }
    }

    /// Plugins asked about an add each see it as the ones before them left
    /// it; one without the `add` permission is not asked; a refusal ends it.
    #[test]
    fn plugins_decide_about_an_add_in_order() {
        let dir = folder("adding", &[
            // Loaded first (a < b < c): moves it and labels it.
            ("a.rhai", "//! permissions: add\nfn on_torrent_adding(t) { #{ save_path: t.save_path + \"/films\", label: \"Films\" } }"),
            // Sees a's folder, and pauses only what is going there.
            ("b.lua", "-- permissions: add\nfunction on_torrent_adding(t) if t.save_path:find('films') then return { paused = true } end end"),
            // No `add`, so never asked - or it would refuse everything.
            ("c.lua", "-- permissions: read\nfunction on_torrent_adding(t) return false end"),
        ]);
        let cfg = test_cfg();
        for (name, perms) in [("a", vec![Permission::Add]), ("b", vec![Permission::Add]), ("c", vec![Permission::Read])] {
            grant(&cfg, name, &perms.into_iter().collect());
        }
        let mut plugins = load(|_| Vec::new(), &cfg, &discover(&dir).unwrap());
        assert_eq!(plugins.len(), 3);
        let info = json!({ "name": "Film", "save_path": "/dl", "label": "", "paused": false });
        let d = decide_adding(&mut plugins, info.clone());
        assert_eq!(d.save_path.as_deref(), Some("/dl/films"));
        assert_eq!(d.label.as_deref(), Some("Films"));
        assert_eq!(d.paused, Some(true));
        assert_eq!(d.reject, None);

        let dir = folder("adding-refused", &[
            ("a.lua", "-- permissions: add\nfunction on_torrent_adding(t) return { reject = 'no ISOs' } end"),
            ("b.lua", "-- permissions: add\nfunction on_torrent_adding(t) return { label = 'never' } end"),
        ]);
        for name in ["a", "b"] {
            grant(&cfg, name, &[Permission::Add].into_iter().collect());
        }
        let mut plugins = load(|_| Vec::new(), &cfg, &discover(&dir).unwrap());
        let d = decide_adding(&mut plugins, info);
        // Named as the window names it.
        assert_eq!(d.reject.as_deref(), Some("A: no ISOs"));
        assert_eq!(d.label, None, "a refusal is the end of it");
    }

    /// A Configuration on an in-memory database, for load()'s consent check.
    pub(super) fn test_cfg() -> Configuration {
        let db = Arc::new(crate::core::database::Database::open_in_memory().unwrap());
        db.migrate().unwrap();
        Configuration::new(db)
    }

    /// Torrent events only reach plugins allowed to see torrents; these
    /// tests are about dispatch, so their plugins are given `read`.
    fn readers(mut plugins: Vec<Plugin>) -> Vec<Plugin> {
        for p in &mut plugins {
            p.perms.insert(Permission::Read);
        }
        plugins
    }

    /// The buffer each test's scripts record into.
    fn recorder() -> Arc<Mutex<Vec<String>>> {
        Arc::new(Mutex::new(Vec::new()))
    }

    /// The three things dispatch has to get right at once: call the handler
    /// that matches, skip the plugin that does not define it, and keep going
    /// after one that fails.
    use crate::bittorrent::session::SessionError;

    /// A translator for the dispatch tests. They care which hook ran, not what
    /// language it was told in.
    fn en() -> crate::ui::translator::Translator {
        crate::ui::translator::Translator::load(Path::new("no-such-lang-dir"), "en-US")
    }

    #[test]
    fn dispatch_calls_matching_handlers_and_survives_a_failing_one() {
        let dir = folder(
            "dispatch",
            &[
                // Sorted load order puts this first, so it throws before the
                // plugin that records - which is the point.
                ("a_broken.rhai", r#"fn on_torrent_completed(hash, name) { throw "boom"; }"#),
                (
                    "b_good.rhai",
                    r#"fn on_torrent_completed(hash, name) { record("done:" + name); }"#,
                ),
                ("c_other.rhai", r#"fn on_error(message) { record("err"); }"#),
            ],
        );

        let seen = recorder();
        let scripts = discover(&dir).unwrap();
        assert_eq!(scripts.len(), 3, "every .rhai file is discovered");

        let log2 = seen.clone();
        let mut plugins = readers(load(|_| recording(log2.clone()), &test_cfg(), &scripts));
        assert_eq!(plugins.len(), 3, "every script compiles and loads");

        dispatch(
            &mut plugins,
            &en(),
            SessionEvent::TorrentCompleted {
                hash: "abc".into(),
                name: "Ubuntu".into(),
            },
        );

        assert_eq!(
            *seen.lock().unwrap(),
            vec!["done:Ubuntu"],
            "the matching handler ran; the throwing plugin did not stop it and \
             the on_error-only plugin was not called"
        );

        // The same plugins without `read` hear of no torrent at all.
        for p in &mut plugins {
            p.perms.remove(&Permission::Read);
        }
        seen.lock().unwrap().clear();
        dispatch(&mut plugins, &en(), SessionEvent::TorrentCompleted { hash: "abc".into(), name: "Ubuntu".into() });
        assert!(seen.lock().unwrap().is_empty(), "a plugin without `read` was told of a torrent");
    }

    /// A syntax error is one plugin's problem, not the host's.
    #[test]
    fn a_script_that_does_not_compile_is_skipped() {
        let dir = folder(
            "badsyntax",
            &[
                ("broken.rhai", "fn on_error(message) { this is not rhai"),
                ("fine.rhai", r#"fn on_error(message) { record("ok"); }"#),
            ],
        );

        let seen = recorder();
        let log2 = seen.clone();
        let mut plugins = readers(load(|_| recording(log2.clone()), &test_cfg(), &discover(&dir).unwrap()));
        assert_eq!(plugins.len(), 1, "only the valid script loads");

        dispatch(
            &mut plugins,
            &en(),
            SessionEvent::Error(SessionError::raw("disk full")),
        );
        assert_eq!(*seen.lock().unwrap(), vec!["ok"]);

    }

    /// Arity is part of the match: a handler taking the wrong number of
    /// arguments is a mistake to report, not a call to make.
    #[test]
    fn a_handler_with_the_wrong_arity_is_not_called() {
        let dir = folder(
            "arity",
            &[("wrong.rhai", r#"fn on_torrent_completed(hash) { record("nope"); }"#)],
        );

        let seen = recorder();
        let log2 = seen.clone();
        let mut plugins = readers(load(|_| recording(log2.clone()), &test_cfg(), &discover(&dir).unwrap()));

        dispatch(
            &mut plugins,
            &en(),
            SessionEvent::TorrentCompleted {
                hash: "abc".into(),
                name: "Ubuntu".into(),
            },
        );

        assert!(seen.lock().unwrap().is_empty());
    }

    /// The documented example has to stay valid Rhai and keep defining the
    /// handlers the docs say it does - otherwise the first thing anyone copies
    /// is broken.
    #[test]
    fn the_documented_example_compiles_and_defines_its_handlers() {
        let source = include_str!("../../docs/plugins/example.rhai");
        let plugin = compiled(
            "example",
            Script::Rhai(Box::new(rhai_host::RhaiScript::compile_only(source).expect("docs/plugins/example.rhai must compile"))),
        );

        for (handler, arity) in [
            ("on_session_start", 0),
            ("on_torrent_added", 2),
            ("on_torrent_completed", 2),
            ("on_error", 1),
        ] {
            assert!(
                plugin.handles(handler, arity),
                "the example should define {handler}/{arity}"
            );
        }
    }

    /// A click on a plugin's file-menu item reaches that plugin, with the file
    /// it was used on, and reaches nobody else.
    #[test]
    fn a_file_menu_click_carries_the_file_to_one_plugin() {
        let dir = folder(
            "filemenu",
            &[
                (
                    "mine.rhai",
                    r#"fn on_file_menu(id, hash, index, name) {
                           record(id + "|" + hash + "|" + index + "|" + name);
                       }"#,
                ),
                // Same handler, not addressed: a second plugin must not see it.
                (
                    "other.rhai",
                    r#"fn on_file_menu(id, hash, index, name) { record("other"); }"#,
                ),
            ],
        );

        let seen = recorder();
        let scripts = discover(&dir).unwrap();
        let log2 = seen.clone();
        let mut plugins = readers(load(|_| recording(log2.clone()), &test_cfg(), &scripts));

        deliver_ui(
            &mut plugins,
            ui::UiEvent::FileMenu {
                plugin: "mine".into(),
                id: "play".into(),
                hash: "abc".into(),
                index: 2,
                name: "ep01.mkv".into(),
            },
        );

        assert_eq!(*seen.lock().unwrap(), vec!["play|abc|2|ep01.mkv"]);

        // A plugin that never declared the handler is not an error, and a name
        // nobody has is not a panic.
        deliver_ui(
            &mut plugins,
            ui::UiEvent::FileMenu {
                plugin: "nobody".into(),
                id: "play".into(),
                hash: "abc".into(),
                index: 0,
                name: "x.mkv".into(),
            },
        );
        assert_eq!(seen.lock().unwrap().len(), 1, "nothing else ran");

    }

    /// The player example is the first thing anyone will copy for "run a
    /// program from a plugin", so it has to compile and to declare the
    /// handlers the file menu actually calls.
    #[test]
    fn the_player_example_compiles_and_handles_the_file_menu() {
        let source = include_str!("../../docs/plugins/player.rhai");
        let plugin = compiled(
            "player",
            Script::Rhai(Box::new(rhai_host::RhaiScript::compile_only(source).expect("docs/plugins/player.rhai must compile"))),
        );

        for (handler, arity) in [
            ("on_session_start", 0),
            ("on_file_menu", 4),
            ("on_ui_configure", 0),
            ("on_ui_form", 2),
        ] {
            assert!(
                plugin.handles(handler, arity),
                "the player example should define {handler}/{arity}"
            );
        }

        // It cannot work without `execute`, and asking for more than it uses
        // is the thing the permission prompt exists to make visible.
        let (asked, unknown) = declared(source);
        assert!(unknown.is_empty(), "its header has no typo in it");
        assert_eq!(
            asked,
            [
                Permission::Read,
                Permission::Notify,
                Permission::Data,
                Permission::Ui,
                Permission::Execute,
            ]
            .into_iter()
            .collect::<BTreeSet<_>>(),
        );
    }

    /// Every `t("key")` in every shipped plugin has a string, and no language
    /// carries a key nothing asks for.
    ///
    /// Silent otherwise: a missing key renders as the key, which looks like a
    /// typo in the plugin rather than a gap in its translations.
    #[test]
    fn the_shipped_plugins_match_their_catalogues() {
        use std::collections::BTreeSet;

        // (name, script, catalogue, keys the scan cannot see whole)
        let shipped: [(&str, &str, &str, &[&str]); 5] = [
            (
                "example",
                include_str!("../../docs/plugins/example.rhai"),
                include_str!("../../docs/plugins/example_translations.json"),
                &[],
            ),
            (
                "rss",
                include_str!("../../docs/plugins/rss.rhai"),
                include_str!("../../docs/plugins/rss_translations.json"),
                &[],
            ),
            (
                // `t("player_" + id)` is built at run time, so the scan sees
                // only the prefix - the four ids are named here instead.
                "player",
                include_str!("../../docs/plugins/player.rhai"),
                include_str!("../../docs/plugins/player_translations.json"),
                // Derived below from the plugin's own PLAYERS table rather
                // than listed here: the dropdown labels are built as
                // `t("player_" + id)`, which the scan cannot see, and a list
                // written out by hand would let a newly added player ship with
                // no string at all - visible only as a raw key in the dropdown.
                &[],
            ),
            (
                "diskguard",
                include_str!("../../docs/plugins/diskguard.lua"),
                include_str!("../../docs/plugins/diskguard_translations.json"),
                &[],
            ),
            (
                "search",
                include_str!("../../docs/plugins/search.lua"),
                include_str!("../../docs/plugins/search_translations.json"),
                &[],
            ),
        ];

        for (name, source, json, extra) in shipped {
            let catalogue: super::strings::Catalog =
                serde_json::from_str(json).unwrap_or_else(|e| panic!("{name}: {e}"));

            let mut wanted: BTreeSet<String> = extra.iter().map(|k| (*k).to_owned()).collect();

            // Keys built at run time from a table in the script itself. Each
            // `#{ id: "x", os: [...] }` in the player's PLAYERS list becomes a
            // `player_x` label, so the two are tied together here instead of
            // being kept in step by hand.
            for (at, _) in source.match_indices("id: \"") {
                let tail = &source[at + 5..];
                let Some(end) = tail.find('"') else { continue };
                let id = &tail[..end];
                let after = tail[end..]
                    .trim_start_matches('"')
                    .trim_start()
                    .trim_start_matches(',')
                    .trim_start();
                if after.starts_with("os:") {
                    wanted.insert(format!("player_{id}"));
                }
            }
            let bytes = source.as_bytes();
            let mut rest = source;
            while let Some(at) = rest.find("t(\"") {
                let absolute = rest.as_ptr() as usize - source.as_ptr() as usize + at;
                // `split("` also ends in `t("`. The character before has to be
                // one a name cannot end with.
                let part_of_a_name = absolute > 0
                    && (bytes[absolute - 1].is_ascii_alphanumeric() || bytes[absolute - 1] == b'_');
                let tail = &rest[at + 3..];
                let Some(end) = tail.find('"') else { break };
                if !part_of_a_name {
                    wanted.insert(tail[..end].to_owned());
                }
                rest = &tail[end..];
            }
            // Fragments of a built key, and the empty string from `t("")`-shaped
            // noise, are not keys.
            wanted.retain(|k| !k.is_empty() && !k.ends_with('_'));

            let english: BTreeSet<String> = catalogue
                .get("en-US")
                .unwrap_or_else(|| panic!("{name} has no en-US"))
                .keys()
                .cloned()
                .collect();

            let missing: Vec<&String> = wanted.difference(&english).collect();
            assert!(missing.is_empty(), "{name}: en-US has no string for {missing:?}");

            let unused: Vec<&String> = english.difference(&wanted).collect();
            assert!(unused.is_empty(), "{name}: en-US carries {unused:?}, unused");

            // Other languages are checked against en-US, not against the script:
            // a half-translated plugin falls back and is fine, but a key
            // MISSPELLED in one language is a string that silently never shows.
            for (locale, strings) in &catalogue {
                let strays: Vec<&String> =
                    strings.keys().filter(|k| !english.contains(*k)).collect();
                assert!(strays.is_empty(), "{name}/{locale} carries {strays:?}, not in en-US");
            }
        }
    }

    /// A shipped plugin older than the copy this build carries is offered the
    /// newer one, and installing it puts it in place, translations and all;
    /// one as new, or a plugin that is not ours, is offered nothing.
    #[test]
    fn a_newer_shipped_plugin_is_offered() {
        let scratch = crate::bittorrent::ScratchDir::new("plugins-shipped");
        let dir = scratch.join("plugins");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("search.lua"), "-- version: 0.9\n").unwrap();
        std::fs::write(dir.join("mine.lua"), "-- version: 0.1\n").unwrap();
        let cfg = test_cfg();
        let offered = || scan(&dir, &cfg).into_iter().filter_map(|p| p.shipped.map(|v| (p.name, v))).collect::<Vec<_>>();
        let ours = install::header(include_str!("../../docs/plugins/search.lua"), "version").unwrap();

        assert_eq!(offered(), [(String::from("search"), ours)]);
        assert_eq!(install_shipped(&dir, "search"), Ok(String::from("search")));
        assert_eq!(std::fs::read_to_string(dir.join("search.lua")).unwrap(), include_str!("../../docs/plugins/search.lua"));
        assert!(strings::catalogue_path(&dir.join("search.lua")).exists());
        assert!(offered().is_empty(), "now as new as ours");
        assert!(install_shipped(&dir, "mine").is_err());
    }

    /// The Torznab plugin a 0.5.0 profile still has is flagged once the search
    /// plugin that replaced it is on beside it - and only then.
    #[test]
    fn torznab_beside_search_is_flagged() {
        let scratch = crate::bittorrent::ScratchDir::new("plugins-replaced");
        let dir = scratch.join("plugins");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("torznab.lua"), "-- old\n").unwrap();
        std::fs::write(dir.join("search.lua"), "-- new\n").unwrap();
        let cfg = test_cfg();
        let flagged = || scan(&dir, &cfg).into_iter().filter(|p| p.replaced).map(|p| p.name).collect::<Vec<_>>();

        assert_eq!(flagged(), ["torznab"], "both on");
        set_enabled(&cfg, "torznab", false);
        assert!(flagged().is_empty(), "torznab off");
        set_enabled(&cfg, "torznab", true);
        set_enabled(&cfg, "search", false);
        assert!(flagged().is_empty(), "search off");
    }

    /// A missing plugin folder is the normal state, not an error.
    #[test]
    fn a_missing_folder_yields_no_plugins() {
        let dir = std::env::temp_dir().join("nanotorrent-plugins-does-not-exist");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(discover(&dir).unwrap().is_empty());
    }

    /// The switch survives a round trip, a broken plugin still reports as
    /// enabled, and a switched-off one is not compiled away into looking fine.
    #[test]
    fn per_plugin_switch_and_error_reporting() {
        use crate::core::database::Database;

        let dir = folder(
            "switches",
            &[
                ("good.rhai", "fn on_session_start() { }"),
                ("broken.rhai", "fn on_session_start( {"),
            ],
        );
        let db = Arc::new(Database::open_in_memory().unwrap());
        db.migrate().unwrap();
        let cfg = Configuration::new(db);

        let by_name = |v: Vec<PluginInfo>| -> std::collections::BTreeMap<String, PluginInfo> {
            v.into_iter().map(|p| (p.name.clone(), p)).collect()
        };

        // Nothing switched off yet: both on, only the broken one carries an error.
        let found = by_name(scan(&dir, &cfg));
        assert_eq!(found.len(), 2, "expected both scripts");
        assert!(found["good"].enabled && found["good"].error.is_none());
        assert!(
            found["broken"].enabled && found["broken"].error.is_some(),
            "a plugin that does not compile must still read as enabled, with the reason"
        );

        // Switch one off, and back on again.
        set_enabled(&cfg, "good", false);
        let found = by_name(scan(&dir, &cfg));
        assert!(!found["good"].enabled);
        assert!(found["broken"].enabled, "switching one off must not touch the other");

        set_enabled(&cfg, "good", true);
        assert!(by_name(scan(&dir, &cfg))["good"].enabled);
        assert!(
            disabled(&cfg).is_empty(),
            "re-enabling the last one should leave the list empty, not a stray separator"
        );

        // A name with a comma in it, which is why the list is newline-separated.
        set_enabled(&cfg, "a,b", false);
        assert!(disabled(&cfg).contains("a,b"));
    }

    /// Every permission round-trips through its tag and has a description key.
    ///
    /// A permission missing from `ALL` is invisible to the approval prompt but
    /// still grantable by a stored tag, which would be a silent grant. A
    /// missing description key shows the user a humanised key name where the
    /// sentence explaining the risk should be.
    #[test]
    fn every_permission_is_listed_named_and_described() {
        for p in Permission::ALL {
            assert_eq!(Permission::parse(p.tag()), Some(p), "{p:?} does not round-trip");
            assert!(!p.describe_key().is_empty(), "{p:?} has no description key");
            assert!(
                p.describe_key().starts_with("perm_"),
                "{p:?} description key is not a perm_ key"
            );
        }
        // Each tag is its own variant's name: `tag` looks them up by position.
        for p in Permission::ALL {
            assert_eq!(p.tag(), format!("{p:?}").to_lowercase(), "{p:?}");
        }
        // Tags are unique, or two permissions would grant each other.
        let tags: BTreeSet<&str> = Permission::ALL.iter().map(|p| p.tag()).collect();
        assert_eq!(tags.len(), Permission::ALL.len(), "two permissions share a tag");

        assert_eq!(Permission::parse("EXECUTE"), Some(Permission::Execute), "case");
        assert_eq!(Permission::parse("  execute "), Some(Permission::Execute), "spacing");
        assert_eq!(Permission::parse("exec"), None, "not an abbreviation");

        // `execute` is last so it is the line still on screen when someone
        // reaches for Approve. If that ordering is ever changed, change the
        // reasoning in the enum with it.
        assert_eq!(
            Permission::ALL.last(),
            Some(&Permission::Execute),
            "execute must read last in the approval prompt"
        );
    }

    /// The header is read without running anything, and a plugin that asks for
    /// something is held until the user has approved exactly that.
    #[test]
    fn permissions_are_declared_parsed_and_enforced() {
        // --- parsing ---
        let (want, unknown) = declared("//! permissions: read, remove
fn f() {}");
        assert_eq!(want, BTreeSet::from([Permission::Read, Permission::Remove]));
        assert!(unknown.is_empty());

        let (want, unknown) = declared("// permissions: read, wat
");
        assert_eq!(want, BTreeSet::from([Permission::Read]));
        assert_eq!(unknown, vec!["wat"], "a typo must be reported, not swallowed");

        // Only the leading comment block counts: a line further down, or one
        // inside a string, must not widen the request.
        let (want, _) = declared("fn f() { let s = \"// permissions: remove\"; }");
        assert!(want.is_empty(), "a permissions line after code must be ignored");

        assert!(declared("fn f() {}").0.is_empty(), "no header means no permissions");

        // --- the consent gate ---
        let dir = folder(
            "perms",
            &[
                ("quiet.rhai", "fn on_session_start() { }"),
                ("wants.rhai", "//! permissions: read
fn on_session_start() { }"),
            ],
        );
        let cfg = test_cfg();
        let scripts = discover(&dir).unwrap();
        let load_now = |cfg: &Configuration| {
            load(|_| Vec::new(), cfg, &scripts)
                .into_iter()
                .map(|p| p.name)
                .collect::<Vec<_>>()
        };

        // Nothing approved yet: the one asking for nothing still runs, because
        // it can only log; the one asking for `read` is held.
        assert_eq!(load_now(&cfg), vec!["quiet"], "an unapproved request must not load");

        grant(&cfg, "wants", &BTreeSet::from([Permission::Read]));
        assert_eq!(load_now(&cfg), vec!["quiet", "wants"], "approving it should let it load");

        // Consent is to a set, not a flag: approving something else is not
        // approval of what it actually asks for.
        grant(&cfg, "wants", &BTreeSet::from([Permission::Read, Permission::Remove]));
        assert_eq!(
            load_now(&cfg),
            vec!["quiet"],
            "a grant that no longer matches the header must be re-asked"
        );

        revoke(&cfg, "wants");
        assert_eq!(load_now(&cfg), vec!["quiet"], "revoking holds it again");
    }

    /// Can a handler see a `let` from the script's top level? The shipped
    /// example depends on the answer, so it is checked rather than assumed.
    #[test]
    fn top_level_state_is_visible_to_handlers() {
        let engine = Engine::new();
        let ast = engine
            .compile("let counter = 41;
fn bump() { counter += 1; counter }")
            .unwrap();
        let mut scope = Scope::new();
        engine.run_ast_with_scope(&mut scope, &ast).unwrap();
        let got = engine.call_fn::<i64>(&mut scope, &ast, "bump", ()).unwrap();
        assert_eq!(
            got, 42,
            "handlers must see and mutate the script's top-level state - the              shipped example keeps a counter that way"
        );
    }

    /// Every settings key this module writes must exist as a row.
    ///
    /// `Configuration::set` is an UPDATE, so a key with no migration row is
    /// not an error - it silently does nothing. That is precisely how the
    /// Approve button came to look dead: `plugins.grants` was added to a
    /// migration that had already run.
    #[test]
    fn every_plugin_setting_has_a_row_to_write_to() {
        let db = Arc::new(crate::core::database::Database::open_in_memory().unwrap());
        db.migrate().unwrap();
        let cfg = Configuration::new(db);

        for key in [ENABLED_KEY, DISABLED_KEY, GRANTS_KEY] {
            cfg.set(key, &"probe");
            assert_eq!(
                cfg.get_string(key).as_deref(),
                Some("probe"),
                "{key} has no row in the migrations, so set() silently does nothing"
            );
        }
    }

    /// A grant must not outlive the file it was given to: same name, same
    /// declared permissions, different code would otherwise inherit consent.
    #[test]
    fn a_deleted_plugins_approval_is_forgotten() {
        let dir = folder("prune", &[("keeper.rhai", "//! permissions: read
fn f() {}")]);
        let cfg = test_cfg();

        grant(&cfg, "keeper", &BTreeSet::from([Permission::Read]));
        grant(&cfg, "gone", &BTreeSet::from([Permission::Remove]));

        // prune_grants takes an Environment; drive the same logic directly.
        let present: BTreeSet<String> = discover(&dir).unwrap().iter().map(|p| stem(p)).collect();
        for name in grants(&cfg).into_keys() {
            if !present.contains(&name) {
                revoke(&cfg, &name);
            }
        }

        let left = grants(&cfg);
        assert!(left.contains_key("keeper"), "a plugin still on disk keeps its approval");
        assert!(
            !left.contains_key("gone"),
            "a deleted plugin's approval must not wait for the next file of that name"
        );
    }

    /// The start-up sweep itself, over a real profile: approvals and web
    /// holds for plugins no longer on disk are forgotten, so a later file of
    /// that name starts from nothing; one still there keeps both.
    #[test]
    fn start_up_forgets_approvals_and_holds_for_plugins_that_are_gone() {
        let root = std::env::temp_dir().join(format!("nanotorrent-plugins-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let env = Environment::at(root.clone());
        let dir = plugin_dir(&env);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("keeper.lua"), "-- permissions: read").unwrap();
        std::fs::write(dir.join("waiting.lua"), "").unwrap();
        let cfg = test_cfg();
        grant(&cfg, "keeper", &BTreeSet::from([Permission::Read]));
        grant(&cfg, "gone", &BTreeSet::from([Permission::Remove]));
        set_held(&cfg, "waiting", true);
        set_held(&cfg, "ghost", true);

        prune_grants(&env, &cfg);
        assert_eq!(grants(&cfg).into_keys().collect::<Vec<_>>(), ["keeper"]);
        assert_eq!(held(&cfg).into_iter().collect::<Vec<_>>(), ["waiting"], "a hold outlived its file");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// What a reload will pick up: whatever is on disk right now, minus the
    /// plugins that are switched off.
    ///
    /// This is the whole difference between "applies immediately" and "needs a
    /// restart" - the host re-asks this question instead of keeping the list
    /// it was handed at startup.
    #[test]
    fn a_reload_sees_the_settings_as_they_are_now() {
        let dir = folder(
            "reload",
            &[
                ("alpha.rhai", "fn on_session_start() { }"),
                ("beta.rhai", "fn on_session_start() { }"),
                ("notes.txt", "not a plugin"),
            ],
        );
        let cfg = test_cfg();

        let names = |cfg: &Configuration| -> Vec<String> {
            enabled_scripts(&dir, cfg).iter().map(|p| stem(p)).collect()
        };

        // Everything present, nothing switched off. The .txt is not a plugin.
        assert_eq!(names(&cfg), vec!["alpha", "beta"]);

        // Switching one off takes it out of the next load, with no restart in
        // between - the setting is re-read, not remembered.
        set_enabled(&cfg, "beta", false);
        assert_eq!(names(&cfg), vec!["alpha"]);

        set_enabled(&cfg, "beta", true);
        assert_eq!(names(&cfg), vec!["alpha", "beta"]);

        // A plugin deleted while running is simply gone from the next load,
        // rather than an error that stops the others loading.
        std::fs::remove_file(dir.join("alpha.rhai")).unwrap();
        assert_eq!(names(&cfg), vec!["beta"]);
    }

    /// A missing folder is not an error here either: someone can switch
    /// plugins on before they have written one.
    #[test]
    fn a_reload_with_no_plugin_folder_finds_nothing() {
        let dir = std::env::temp_dir().join("nanotorrent-plugins-reload-absent");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(enabled_scripts(&dir, &test_cfg()).is_empty());
    }

    /// A fresh profile gets both examples, switched off.
    #[test]
    fn a_new_profile_is_given_every_example() {
        let scratch = crate::bittorrent::ScratchDir::new("plugins-seed-new");
        let dir = scratch.join("plugins");
        let cfg = test_cfg();

        seed_examples(&dir, &cfg);

        for example in EXAMPLES {
            let file = dir.join(format!("{}.{}", example.name, example.extension));
            assert!(file.exists(), "{} should be written", file.display());
            assert!(disabled(&cfg).contains(example.name), "{} should be switched off", example.name);
            let catalogue = strings::catalogue_path(&file);
            assert!(catalogue.exists(), "{}", catalogue.display());
        }
    }

    /// A plugin folder that cannot be made this time - its parent is a file -
    /// offers nothing and records nothing, so the examples arrive on the first
    /// start that can write them rather than never.
    #[test]
    fn examples_wait_for_a_folder_that_can_be_made() {
        let root = std::env::temp_dir().join(format!("nanotorrent-plugins-seed-blocked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("profile"), "a file where the folder goes").unwrap();
        let dir = root.join("profile").join("plugins");
        let cfg = test_cfg();

        seed_examples(&dir, &cfg);
        assert!(seeded(&cfg).is_empty(), "offered what could not be written");

        std::fs::remove_file(root.join("profile")).unwrap();
        seed_examples(&dir, &cfg);
        assert!(dir.join("example.rhai").is_file() && dir.join("search.lua").is_file());
        assert_eq!(seeded(&cfg).len(), EXAMPLES.len());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The case this exists for: upgrading from a version that only shipped
    /// `example`. The folder is already there, so the old "only if the folder
    /// is missing" rule would have withheld the new plugin forever.
    #[test]
    fn an_existing_profile_is_given_only_what_is_new() {
        let dir = crate::bittorrent::ScratchDir::new("plugins-seed-upgrade");
        // As an older version left it, and edited since.
        std::fs::write(dir.join("example.rhai"), "// mine now").unwrap();
        let cfg = test_cfg();

        seed_examples(&dir, &cfg);

        assert!(dir.join("rss.rhai").exists(), "the new example should arrive");
        assert_eq!(
            std::fs::read_to_string(dir.join("example.rhai")).unwrap(),
            "// mine now",
            "an existing file is someone else's and must not be overwritten"
        );
    }

    /// Deleting an example keeps it deleted, which is the property the old
    /// folder-exists check was really protecting.
    #[test]
    fn a_deleted_example_is_not_written_back() {
        let scratch = crate::bittorrent::ScratchDir::new("plugins-seed-deleted");
        let dir = scratch.join("plugins");
        let cfg = test_cfg();

        seed_examples(&dir, &cfg);
        std::fs::remove_file(dir.join("rss.rhai")).unwrap();

        seed_examples(&dir, &cfg);
        assert!(
            !dir.join("rss.rhai").exists(),
            "an example the user removed must stay removed"
        );
    }

    /// The dispatch test again, in Lua: the same events reach the same
    /// handlers, a throwing plugin does not stop the next, and the two
    /// languages load side by side in one host.
    #[test]
    fn lua_plugins_are_dispatched_like_rhai_ones() {
        let dir = folder(
            "dispatch-lua",
            &[
                ("a_broken.lua", "function on_torrent_completed(hash, name) error('boom') end"),
                ("b_good.lua", "function on_torrent_completed(hash, name) record('lua:' .. name) end"),
                ("c_rhai.rhai", r#"fn on_torrent_completed(hash, name) { record("rhai:" + name); }"#),
                // Lua has no arity to match: a handler that ignores its
                // arguments is still that handler.
                ("d_lazy.lua", "function on_torrent_completed() record('lazy') end"),
            ],
        );

        let seen = recorder();
        let log2 = seen.clone();
        let mut plugins = readers(load(|_| recording(log2.clone()), &test_cfg(), &discover(&dir).unwrap()));
        assert_eq!(plugins.len(), 4, "both languages load");

        dispatch(
            &mut plugins,
            &en(),
            SessionEvent::TorrentCompleted {
                hash: "abc".into(),
                name: "Ubuntu".into(),
            },
        );
        assert_eq!(*seen.lock().unwrap(), vec!["lua:Ubuntu", "rhai:Ubuntu", "lazy"]);
    }

    /// A form's values arrive as a map, and a file-menu index as a number,
    /// in both languages.
    #[test]
    fn ui_events_carry_the_same_values_to_both_languages() {
        let dir = folder(
            "ui-both",
            &[
                (
                    "lp.lua",
                    "function on_ui_form(id, v) record(id .. '=' .. v.folder .. '/' .. v.limit) end
                     function on_ui_form_configure(id, f, v) record(id .. ':' .. f .. '=' .. v.folder) end
                     function on_file_menu(id, hash, index, name) record(math.type(index) .. index) end",
                ),
                (
                    "rp.rhai",
                    r#"fn on_ui_form(id, v) { record(id + "=" + v.folder + "/" + v.limit); }
                       fn on_ui_form_configure(id, f, v) { record(id + ":" + f + "=" + v.folder); }
                       fn on_file_menu(id, hash, index, name) { record(type_of(index) + index); }"#,
                ),
            ],
        );
        let seen = recorder();
        let log2 = seen.clone();
        let mut plugins = readers(load(|_| recording(log2.clone()), &test_cfg(), &discover(&dir).unwrap()));

        for plugin in ["lp", "rp"] {
            deliver_ui(
                &mut plugins,
                ui::UiEvent::Form {
                    plugin: plugin.into(),
                    id: "cfg".into(),
                    values: vec![("folder".into(), "/data".into()), ("limit".into(), "5".into())],
                },
            );
            deliver_ui(
                &mut plugins,
                ui::UiEvent::FormConfigure {
                    plugin: plugin.into(),
                    id: "cfg".into(),
                    field: "site".into(),
                    values: vec![("folder".into(), "/data".into())],
                },
            );
            deliver_ui(
                &mut plugins,
                ui::UiEvent::FileMenu {
                    plugin: plugin.into(),
                    id: "x".into(),
                    hash: "h".into(),
                    index: 3,
                    name: "n".into(),
                },
            );
        }
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["cfg=/data/5", "cfg:site=/data", "integer3", "cfg=/data/5", "cfg:site=/data", "i643"]
        );
    }

    /// Re-adding a torrent is its own event, not a second `added`.
    #[test]
    fn a_duplicate_add_has_its_own_hook() {
        let dir = folder(
            "duplicate",
            &[(
                "d.lua",
                "function on_torrent_added(h, n) record('added') end
                 function on_torrent_duplicate(h, n) record('again:' .. n) end",
            )],
        );
        let seen = recorder();
        let log2 = seen.clone();
        let mut plugins = readers(load(|_| recording(log2.clone()), &test_cfg(), &discover(&dir).unwrap()));
        dispatch(
            &mut plugins,
            &en(),
            SessionEvent::TorrentDuplicate {
                hash: "abc".into(),
                name: "Ubuntu".into(),
            },
        );
        assert_eq!(*seen.lock().unwrap(), vec!["again:Ubuntu"]);
    }

    /// One name is one plugin. `x.lua` and `x.rhai` would share a grant, a
    /// switch, a data store and a window, so only the first loads and the
    /// second says why.
    #[test]
    fn two_files_with_one_name_load_once() {
        let dir = folder(
            "samename",
            &[
                ("x.lua", "function on_session_start() record('lua') end"),
                ("x.rhai", r#"fn on_session_start() { record("rhai"); }"#),
            ],
        );
        let cfg = test_cfg();
        let seen = recorder();
        let log2 = seen.clone();
        let mut plugins = readers(load(|_| recording(log2.clone()), &cfg, &discover(&dir).unwrap()));
        assert_eq!(plugins.len(), 1);
        call_all(&mut plugins, "on_session_start", &[]);
        assert_eq!(*seen.lock().unwrap(), vec!["lua"], "x.lua sorts first and wins");

        let found = scan(&dir, &cfg);
        assert_eq!(found.len(), 2, "both files are listed, so the clash is visible");
        assert!(found[0].error.is_none());
        assert!(
            found[1].error.as_deref().is_some_and(|e| e.contains("already called x")),
            "{:?}",
            found[1].error
        );
    }

    /// A Lua header is read the same way, with either comment style, and the
    /// same consent gate applies to it.
    #[test]
    fn lua_headers_declare_permissions() {
        let (want, unknown) = declared("-- permissions: read, speed\n--- a note\nfunction f() end");
        assert_eq!(want, BTreeSet::from([Permission::Read, Permission::Speed]));
        assert!(unknown.is_empty());
        assert!(declared("local s = '-- permissions: remove'").0.is_empty(), "code ends the header");

        let dir = folder("lua-perms", &[("wants.lua", "-- permissions: read\nfunction on_session_start() end")]);
        let cfg = test_cfg();
        let scripts = discover(&dir).unwrap();
        assert!(load(|_| Vec::new(), &cfg, &scripts).is_empty(), "held until approved");
        grant(&cfg, "wants", &BTreeSet::from([Permission::Read]));
        assert_eq!(load(|_| Vec::new(), &cfg, &scripts).len(), 1);
    }

    /// The grant a plugin's API is built from is exactly what it declared and
    /// was approved for - which is what decides which functions it gets.
    #[test]
    fn the_api_is_built_from_the_approved_grant() {
        let dir = folder("grant-shape", &[("g.lua", "-- permissions: read, notify\nfunction f() end")]);
        let cfg = test_cfg();
        grant(&cfg, "g", &BTreeSet::from([Permission::Read, Permission::Notify]));
        let asked = Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = asked.clone();
        load(
            move |g| {
                seen.borrow_mut().push((g.name.clone(), g.perms.clone()));
                Vec::new()
            },
            &cfg,
            &discover(&dir).unwrap(),
        );
        assert_eq!(
            *asked.borrow(),
            vec![("g".to_owned(), BTreeSet::from([Permission::Read, Permission::Notify]))]
        );
    }

    /// `tick_every` from the top level, or from any handler, sets that one
    /// plugin's interval - bounded below, so a timer cannot become a busy loop.
    #[test]
    fn tick_every_sets_one_plugins_interval() {
        let dir = folder(
            "tick",
            &[
                ("fast.lua", "tick_every(10)"),
                ("slow.rhai", "fn on_session_start() { tick_every(1); }"),
                ("plain.lua", ""),
            ],
        );
        // The plumbing, not the clamp in `api`: a stand-in `tick_every` that
        // writes the request cell the way the real one does.
        let make = |g: &api::Grant| {
            let tick = g.tick.clone();
            vec![api::HostFn::new("tick_every", 1..=1, move |a| {
                tick.set(Some(Duration::from_secs(a.int(0)? as u64)));
                Ok(Value::Null)
            })]
        };
        let mut plugins = load(make, &test_cfg(), &discover(&dir).unwrap());
        call_all(&mut plugins, "on_session_start", &[]);

        let every: BTreeMap<&str, u64> = plugins.iter().map(|p| (p.name.as_str(), p.every.as_secs())).collect();
        assert_eq!(every["fast"], 10, "set from the top level");
        assert_eq!(every["slow"], api::TICK_MIN.as_secs(), "set from a handler, and floored");
        assert_eq!(every["plain"], TICK.as_secs(), "the default otherwise");
    }

    /// The shipped Lua example compiles, defines what the docs say, and asks
    /// for exactly what it uses.
    #[test]
    fn the_lua_example_compiles_and_declares_its_needs() {
        let source = include_str!("../../docs/plugins/diskguard.lua");
        assert_eq!(lua_host::LuaScript::check(Path::new("diskguard.lua"), source), None);

        let (asked, unknown) = declared(source);
        assert!(unknown.is_empty());
        assert_eq!(
            asked,
            BTreeSet::from([
                Permission::Read,
                Permission::Control,
                Permission::Notify,
                Permission::Data,
                Permission::Ui,
            ])
        );

        // Loaded for real, against stand-ins that answer the way a session
        // would, it pauses what is downloading when space runs low and
        // remembers what it paused.
        let dir = folder("diskguard", &[("diskguard.lua", source)]);
        let cfg = test_cfg();
        grant(&cfg, "diskguard", &asked);
        let paused = Rc::new(std::cell::RefCell::new(Vec::new()));
        let resumed = Rc::new(std::cell::RefCell::new(Vec::new()));
        let free = Rc::new(Cell::new(100_i64 * 1024 * 1024));
        let store = Rc::new(std::cell::RefCell::new(BTreeMap::<String, String>::new()));
        let make = {
            let (paused, resumed, free, store) = (paused.clone(), resumed.clone(), free.clone(), store.clone());
            move |_: &api::Grant| {
                let (p, r, f) = (paused.clone(), resumed.clone(), free.clone());
                let (s1, s2) = (store.clone(), store.clone());
                let none = |name: &'static str, n| api::HostFn::new(name, n, |_| Ok(Value::Null));
                vec![
                    api::HostFn::new("torrents", 0..=0, |_| {
                        Ok(json!([
                            { "hash": "a", "name": "A", "paused": false, "remaining": 5 },
                            { "hash": "b", "name": "B", "paused": false, "remaining": 0 },
                            { "hash": "c", "name": "C", "paused": true, "remaining": 5 },
                        ]))
                    }),
                    api::HostFn::new("free_space", 1..=1, move |_| Ok(json!(f.get()))),
                    api::HostFn::new("pause", 1..=1, move |a| {
                        p.borrow_mut().push(a.str(0)?.to_owned());
                        Ok(json!(true))
                    }),
                    api::HostFn::new("resume", 1..=1, move |a| {
                        r.borrow_mut().push(a.str(0)?.to_owned());
                        Ok(json!(true))
                    }),
                    api::HostFn::new("data_get", 1..=1, move |a| Ok(json!(s1.borrow().get(a.str(0)?)))),
                    api::HostFn::new("data_set", 2..=2, move |a| {
                        s2.borrow_mut().insert(a.str(0)?.to_owned(), a.text(1)?);
                        Ok(json!(true))
                    }),
                    api::HostFn::new("t", 1..=3, |a| Ok(json!(a.str(0)?))),
                    none("tick_every", 1..=1),
                    none("notify", 2..=2),
                    none("log", 1..=1),
                    none("ui_window", 1..=1),
                    none("ui_status", 1..=1),
                    none("ui_icon", 1..=1),
                    none("ui_configurable", 1..=1),
                    none("ui_form", 3..=3),
                    none("ui_form_close", 0..=0),
                    none("ui_show", 0..=0),
                ]
            }
        };
        let mut plugins = load(make, &cfg, &discover(&dir).unwrap());
        assert_eq!(plugins.len(), 1, "the example loads against the API it declares");
        call_all(&mut plugins, "on_session_start", &[]);

        // 100 MB free, below the default floor: the one torrent still
        // downloading is paused, the finished and the already-paused are not.
        call_all(&mut plugins, "on_tick", &[]);
        assert_eq!(*paused.borrow(), vec!["a"]);

        // Space comes back: what it paused is resumed, and nothing else.
        free.set(100 * 1024 * 1024 * 1024);
        call_all(&mut plugins, "on_tick", &[]);
        assert_eq!(*resumed.borrow(), vec!["a"]);
    }

    /// Every host function is in the plugin documentation's reference, so a
    /// function added to the API cannot ship undocumented.
    #[test]
    fn every_host_function_is_documented() {
        let api = include_str!("api.rs");
        let docs = include_str!("../../docs/PLUGINS.md");
        let mut missing = Vec::new();
        for (at, _) in api.match_indices("HostFn::new(\"") {
            let tail = &api[at + 13..];
            let name = &tail[..tail.find('"').unwrap()];
            if !docs.contains(&format!("`{name}(")) {
                missing.push(name.to_owned());
            }
        }
        assert!(missing.is_empty(), "docs/PLUGINS.md does not mention {missing:?}");
    }
}
