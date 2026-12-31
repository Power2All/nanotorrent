// The host functions a plugin can call - one list, for every plugin language.
//
// Deliberately the same verbs the web API already exposes, and nothing more.
// Every one of these is a method on Session that the UI and the HTTP layer
// already call, so a plugin cannot reach anything a web client could not - the
// plugin surface is not a second, wider way into the session.
//
// Written once, in terms of JSON values, and handed to each language by a thin
// adapter (`rhai_host`, `lua_host`). That is what keeps Rhai and Lua plugins
// equal: a function added here exists in both, takes the same arguments and
// answers the same way, and the permission that gates it gates it in both.
//
// Not exposed, on purpose: filesystem reads and writes. See the note at the
// end of `host_functions`.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::Permission;
use crate::bittorrent::session::{AddTorrentSource, Session};
use crate::core::configuration::Configuration;

/// Ceiling on one HTTP response, in bytes. Without a cap a hostile URL is an
/// out-of-memory kill for the whole client rather than one bad script.
///
/// `rhai_host::apply_limits` sizes the engine's string ceiling from this,
/// because `http_get` hands the body back AS a string: a smaller string limit
/// means a fetch the engine then refuses to hold, which is not a limit anyone
/// can act on - it just makes every feed over the smaller number fail.
pub(super) const HTTP_LIMIT: usize = 4 * 1024 * 1024;

/// How long a plugin's HTTP call may take. The plugin thread is shared with
/// event dispatch, so a server that accepts and then stalls would otherwise
/// hold up every other plugin. `resolve_magnet` waits no longer, for the same
/// reason.
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Ceiling on one plugin's key/value store, in bytes of stored JSON. The store
/// lives in the settings database, which is not a place to put a cache of
/// every item a feed has ever published.
const DATA_LIMIT: usize = 64 * 1024;

/// Most items one plugin may put in its menu. A plugin gets one dropdown, so
/// this is the whole of the menu bar it can occupy.
const MENU_ITEMS_MAX: usize = 20;

/// The longest status-bar text or column cell a plugin may set, in
/// characters. A status bar is one line shared with the client's own
/// figures; anything longer belongs in the plugin's window.
const SHORT_TEXT_MAX: usize = 120;

/// Longest link a search result may carry.
const LINK_MAX: usize = 8192;
/// Lines in a plugin's details section.
const DETAILS_ROWS_MAX: usize = 50;

/// One plugin's column values: one per torrent, and nobody has this many.
const COLUMN_VALUES_MAX: usize = 50_000;

/// How deep `parse_xml` will recurse before giving up. Depth is the one thing
/// the byte cap does not bound - a few hundred bytes of nested tags is enough
/// to blow the stack.
const XML_DEPTH: usize = 64;

/// The range `tick_every` accepts. Five seconds is often enough for anything a
/// torrent client does and rare enough that a plugin cannot turn its timer into
/// a busy loop; a day is the longest interval that still reads as "a timer".
pub(super) const TICK_MIN: Duration = Duration::from_secs(5);
const TICK_MAX: Duration = Duration::from_secs(24 * 60 * 60);

/// The largest rate `set_speed_limits` takes, in KB/s - the same bound the
/// command line and Preferences use, so a plugin cannot store a value no other
/// way of setting it would accept.
const RATE_MAX: i64 = 10_000_000;

/// Most columns `piece_map` will draw. The desktop's bar is a few hundred; a
/// plugin asking for a million is asking for a million-element array.
const PIECE_COLUMNS_MAX: i64 = 4096;

/// Standard base64 into bytes, for `add_torrent_file`.
///
/// The `base64` crate is already a dependency, but it is reached for through
/// this one seam so a malformed string from a plugin is `None` rather than an
/// error type crossing into a script.
pub(crate) fn decode_base64(s: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    let s = s.trim();
    // Unpadded as well as padded. `STANDARD` refuses a string missing its `=`,
    // and base64 assembled by hand in a script often is - which would surface
    // as `add_torrent_file` returning false with nothing to explain it. The
    // unpadded reading is unambiguous, so accepting it costs nothing.
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(s))
        .ok()
}

/// A host function's body: arguments in, an answer or an error out.
pub type HostCall = Rc<dyn Fn(&[Value]) -> Result<Value, String>>;

/// One function a plugin can call, in no particular language.
///
/// `arities` is every argument count it takes: `remove(hash)` and
/// `remove(hash, delete_files)` are one function with arities `1..=2`, which
/// Rhai registers as two overloads and Lua as one function that counts.
pub struct HostFn {
    pub name: &'static str,
    pub arities: RangeInclusive<usize>,
    /// The body. An `Err` becomes a script error at the call site, the way a
    /// wrong argument should: loudly, where the mistake is.
    pub call: HostCall,
}

impl HostFn {
    pub fn new(
        name: &'static str,
        arities: RangeInclusive<usize>,
        body: impl Fn(Args) -> Result<Value, String> + 'static,
    ) -> Self {
        HostFn {
            name,
            arities,
            // Nothing more from a host the watchdog has replaced.
            call: Rc::new(move |values| {
                if super::abandoned() {
                    return Err(String::from("the plugin host was restarted"));
                }
                body(Args { name, values })
            }),
        }
    }
}

/// What one plugin was given: its name, its approved permissions, its strings,
/// and the cell `tick_every` writes its timer into.
pub struct Grant {
    pub name: String,
    pub perms: BTreeSet<Permission>,
    pub strings: super::strings::Strings,
    /// Set by `tick_every`, taken by the host loop - which owns the timer, so
    /// this is a request rather than the interval itself.
    pub tick: Rc<Cell<Option<Duration>>>,
}

/// A host function's arguments, read with the type each one should be.
///
/// Each reader names the function and the argument in its error, so a script
/// passing a number where a hash goes is told so at the call site - the same
/// strictness a typed Rhai signature used to give, in words a Lua author gets
/// too.
pub struct Args<'a> {
    name: &'static str,
    values: &'a [Value],
}

impl<'a> Args<'a> {
    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub(super) fn wrong(&self, i: usize, what: &str) -> String {
        format!("{}: argument {} must be {what}", self.name, i + 1)
    }

    /// The value as it came, or null past the end.
    pub fn get(&self, i: usize) -> &'a Value {
        self.values.get(i).unwrap_or(&Value::Null)
    }

    pub fn str(&self, i: usize) -> Result<&'a str, String> {
        self.get(i).as_str().ok_or_else(|| self.wrong(i, "a string"))
    }

    /// A string, or a number or boolean written out as one - for what is shown
    /// or stored as text (`log`, `t`'s arguments, `data_set`), where refusing
    /// `log(3)` would be pedantry.
    pub fn text(&self, i: usize) -> Result<String, String> {
        match self.get(i) {
            Value::String(s) => Ok(s.clone()),
            Value::Number(n) => Ok(n.to_string()),
            Value::Bool(b) => Ok(b.to_string()),
            _ => Err(self.wrong(i, "text")),
        }
    }

    /// A whole number. A float with no fraction counts: Lua's `/` always makes
    /// one, and `files()[i].index * 1.0` is still that file.
    pub fn int(&self, i: usize) -> Result<i64, String> {
        number_to_int(self.get(i)).ok_or_else(|| self.wrong(i, "a whole number"))
    }

    pub fn bool(&self, i: usize) -> Result<bool, String> {
        self.get(i).as_bool().ok_or_else(|| self.wrong(i, "true or false"))
    }

    /// A number, or nothing: `()` in Rhai, `nil` in Lua.
    pub fn opt_num(&self, i: usize) -> Result<Option<f64>, String> {
        match self.get(i) {
            Value::Null => Ok(None),
            Value::Number(n) => Ok(n.as_f64()),
            _ => Err(self.wrong(i, "a number or nothing")),
        }
    }

    /// A whole number, or nothing. A fraction is rounded rather than refused:
    /// "seed for 90.5 minutes" means about ninety, not an error.
    pub fn opt_int(&self, i: usize) -> Result<Option<i64>, String> {
        match self.get(i) {
            Value::Null => Ok(None),
            Value::Number(n) => Ok(n.as_i64().or_else(|| n.as_f64().map(|f| f.round() as i64))),
            _ => Err(self.wrong(i, "a whole number or nothing")),
        }
    }

    /// A list. An empty map counts as an empty list: Lua cannot tell `{}`
    /// apart from either, and an empty set of rows should clear the rows.
    pub fn list(&self, i: usize) -> Result<&'a [Value], String> {
        match self.get(i) {
            Value::Array(items) => Ok(items),
            Value::Object(map) if map.is_empty() => Ok(&[]),
            _ => Err(self.wrong(i, "a list")),
        }
    }
}

fn number_to_int(v: &Value) -> Option<i64> {
    let n = v.as_number()?;
    n.as_i64().or_else(|| {
        n.as_f64()
            .filter(|f| f.fract() == 0.0 && f.abs() < 9.0e15)
            .map(|f| f as i64)
    })
}

/// Anything serialisable, as the value a script gets back. `()` becomes null,
/// which each language turns into its own "nothing".
fn ok<T: serde::Serialize>(v: T) -> Result<Value, String> {
    serde_json::to_value(v).map_err(|e| e.to_string())
}

/// One text field out of a map a plugin built, or "" if it left it out.
///
/// Missing rather than wrong: a row without a subtitle is ordinary, and a
/// throw here would abort a handler over a cosmetic omission. A number is
/// written out, because `{ id = 3 }` is how a Lua table says an id.
pub(super) fn text_field(map: &Value, key: &str) -> String {
    map.get(key).map(as_text).unwrap_or_default()
}

/// A string, number or boolean as text; anything else as nothing.
fn as_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

/// Most of one plugin log line that is kept, in characters.
const LOG_LINE: usize = 2000;
/// Most plugin log lines written per minute; the rest are dropped.
const LOG_LINES_PER_MINUTE: u32 = 120;

/// Write a plugin's `log` / Lua `print` line to the log file - bounded. The
/// log is never rotated, and a plugin needs no permission to log: unbounded,
/// a script logging 8 MB strings from a five-second timer filled the disk.
pub(crate) fn plugin_log(text: &str) {
    match log_admit() {
        Some(true) => tracing::info!(target: "plugin", "{}", log_text(text)),
        Some(false) => tracing::warn!(
            target: "plugin",
            "more than {LOG_LINES_PER_MINUTE} plugin log lines this minute; dropping the rest"
        ),
        None => {}
    }
}

/// This thread's next log line: `Some(true)` to write it, `Some(false)` for
/// the first one over the minute's budget (which says so), `None` after.
fn log_admit() -> Option<bool> {
    use std::cell::Cell;
    use std::time::Instant;
    thread_local! {
        static WINDOW: Cell<Option<(Instant, u32)>> = const { Cell::new(None) };
    }
    let now = Instant::now();
    let (start, count) = match WINDOW.get() {
        Some((start, count)) if now.duration_since(start).as_secs() < 60 => (start, count + 1),
        _ => (now, 1),
    };
    WINDOW.set(Some((start, count)));
    match count {
        c if c <= LOG_LINES_PER_MINUTE => Some(true),
        c if c == LOG_LINES_PER_MINUTE + 1 => Some(false),
        _ => None,
    }
}

/// At most LOG_LINE characters of `text`, cut on a character boundary.
fn log_text(text: &str) -> std::borrow::Cow<'_, str> {
    match text.char_indices().nth(LOG_LINE) {
        Some((cut, _)) => format!("{}... ({} bytes)", &text[..cut], text.len()).into(),
        None => text.into(),
    }
}

/// Every function this plugin may call, and nothing it may not.
///
/// A function whose permission is missing is NOT in the list, rather than in
/// it and refusing at call time. A script that reaches past its grant
/// therefore fails with "function not found" (Rhai) or "attempt to call a nil
/// value" (Lua) - loudly, at the call site, with no way to probe for what
/// exists behind a permission it does not hold.
pub fn host_functions(session: &Arc<Session>, cfg: &Arc<Configuration>, grant: &Grant) -> Vec<HostFn> {
    let has = |p: Permission| grant.perms.contains(&p);
    let name = grant.name.as_str();
    let mut f: Vec<HostFn> = Vec::new();

    // ---- needing no permission -------------------------------------------
    // Which platform this is running on, so a plugin can offer only what
    // exists here - a macOS-only player in a Linux dropdown is an option that
    // can only disappoint. It says nothing a plugin could not infer from the
    // shape of the paths it is already allowed to see.
    f.push(HostFn::new("os", 0..=0, |_| {
        ok(match std::env::consts::OS {
            "windows" => "windows",
            "macos" => "macos",
            // Everything else is close enough to Linux for a plugin's
            // purposes: the BSDs run the same players off the same PATH.
            _ => "linux",
        })
    }));

    // The plugin's own strings. It reads the plugin's own file, sitting beside
    // the plugin, saying what the plugin already says. A script with no
    // `.json` gets its keys back, so `t()` is safe to write before anybody has
    // translated anything.
    let s = grant.strings.clone();
    f.push(HostFn::new("t", 1..=3, move |a| {
        let key = a.str(0)?;
        ok(match a.len() {
            1 => s.get(key),
            2 => s.get1(key, &a.text(1)?),
            _ => s.get2(key, &a.text(1)?, &a.text(2)?),
        })
    }));

    // The same log file as everything else, under the `plugin` target, so a
    // misbehaving script is findable after the fact. Bounded: see plugin_log.
    f.push(HostFn::new("log", 1..=1, |a| {
        // Read first: inside the macro it is only read when INFO is being
        // logged, so a wrong argument would fail or not by the log level.
        plugin_log(&a.text(0)?);
        ok(())
    }));

    // Seconds since the Unix epoch. A clock reveals nothing a script could not
    // already infer from how often it is ticked, and without one "ignore this
    // rule for a week" cannot be written at all.
    f.push(HostFn::new("now", 0..=0, |_| {
        ok(std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0))
    }));

    // How often `on_tick` runs for this plugin. One minute unless it says
    // otherwise; bounded, so a timer cannot become a busy loop.
    let tick = grant.tick.clone();
    f.push(HostFn::new("tick_every", 1..=1, move |a| {
        let secs = a.int(0)?.clamp(TICK_MIN.as_secs() as i64, TICK_MAX.as_secs() as i64);
        tick.set(Some(Duration::from_secs(secs as u64)));
        ok(secs)
    }));

    // Arithmetic on a string the plugin already holds. Without these a feed
    // reader means writing an XML parser in the script, which is the kind of
    // thing that makes a subsystem technically possible and practically not
    // worth it.
    f.push(HostFn::new("parse_json", 1..=1, |a| {
        Ok(serde_json::from_str(a.str(0)?).unwrap_or(Value::Null))
    }));
    f.push(HostFn::new("parse_xml", 1..=1, |a| Ok(xml_value(a.str(0)?).unwrap_or(Value::Null))));
    f.extend(regex_functions());

    // An icon for the plugin's window, menu and row in Preferences. No
    // permission: it is a glyph drawn by the client, and refusing markup is
    // done by `sanitise_icon`, not by who may call this.
    let plugin = name.to_owned();
    f.push(HostFn::new("ui_icon", 1..=1, move |a| {
        let path = sanitise_icon(a.str(0)?);
        super::ui::update(&plugin, move |ui| ui.icon = path.clone());
        ok(())
    }));

    // ---- reading the session ----------------------------------------------
    if has(Permission::Read) {
        read_functions(&mut f, session, cfg);
    }

    // ---- driving the session ----------------------------------------------
    if has(Permission::Control) {
        for (name, act) in [
            ("pause", Session::pause as fn(&Session, &str)),
            ("resume", Session::resume),
            ("recheck", Session::recheck),
            ("reannounce", Session::reannounce),
        ] {
            let s = session.clone();
            f.push(HostFn::new(name, 1..=1, move |a| {
                act(&s, a.str(0)?);
                ok(())
            }));
        }

        // Named rather than numeric: "queue_move(h, 2)" says nothing at the
        // call site, and an unknown name is a typo worth reporting as false.
        let s = session.clone();
        f.push(HostFn::new("queue_move", 2..=2, move |a| {
            let hash = a.str(0)?;
            let Ok(to) = serde_json::from_value(Value::from(a.str(1)?)) else {
                return ok(false);
            };
            s.move_in_queue(hash, to);
            ok(true)
        }));

        let s = session.clone();
        f.push(HostFn::new("set_file_priority", 3..=3, move |a| {
            let hash = a.str(0)?;
            let Ok(index) = usize::try_from(a.int(1)?) else {
                return ok(());
            };
            s.set_file_priority(hash, index, a.int(2)?);
            ok(())
        }));

        // Two calls behind one function: they are one decision in the UI and
        // in the web API, and a plugin setting only half of a share limit is
        // far more likely to be a bug than an intention. Nothing clears an
        // override; a number sets it.
        let s = session.clone();
        f.push(HostFn::new("set_share_limits", 3..=3, move |a| {
            let hash = a.str(0)?;
            s.set_ratio_limit(hash, a.opt_num(1)?);
            s.set_seed_time_limit(hash, a.opt_int(2)?);
            ok(())
        }));

        // The name shown in the list. Nothing on disk changes - that is
        // `rename_folder`, under `storage`.
        let s = session.clone();
        f.push(HostFn::new("rename", 2..=2, move |a| {
            s.rename(a.str(0)?, a.str(1)?);
            ok(())
        }));
    }

    // Two arities rather than a default argument: `remove(hash)` deleting
    // files by accident is the kind of mistake a plugin author only makes once.
    if has(Permission::Remove) {
        let s = session.clone();
        f.push(HostFn::new("remove", 1..=2, move |a| {
            let delete_files = if a.len() == 2 { a.bool(1)? } else { false };
            s.remove(a.str(0)?, delete_files);
            ok(())
        }));
    }

    // ---- trackers -----------------------------------------------------------
    // Both permissions, deliberately. Editing a tracker is a control operation
    // whose effect is disclosure: the torrent announces to whatever the plugin
    // put there. A script holding only `control` can stop and start a torrent;
    // it cannot redirect where that torrent tells the world about itself.
    if has(Permission::Control) && has(Permission::Network) {
        let s = session.clone();
        f.push(HostFn::new("add_tracker", 3..=3, move |a| {
            let (hash, url) = (a.str(0)?, a.str(1)?);
            let Ok(tier) = usize::try_from(a.int(2)?) else {
                return ok(false);
            };
            // The session validates the URL against the same rule the UI
            // uses, so a plugin cannot smuggle in a scheme the app refuses by
            // hand.
            ok(s.add_tracker(hash, url, tier))
        }));
        let s = session.clone();
        f.push(HostFn::new("edit_tracker", 3..=3, move |a| {
            ok(s.edit_tracker(a.str(0)?, a.str(1)?, a.str(2)?))
        }));
        let s = session.clone();
        f.push(HostFn::new("remove_tracker", 2..=2, move |a| {
            s.remove_tracker(a.str(0)?, a.str(1)?);
            ok(())
        }));
    }

    if has(Permission::Storage) {
        // `set_location` is where it WILL live, without moving what is
        // already there. The pair of them is why both are under `storage`
        // rather than `control`.
        for (name, act) in [
            ("move_storage", Session::move_storage as fn(&Session, &str, &str)),
            ("set_location", Session::set_location),
        ] {
            let s = session.clone();
            f.push(HostFn::new(name, 2..=2, move |a| {
                act(&s, a.str(0)?, a.str(1)?);
                ok(())
            }));
        }

        // The torrent's own folder on disk, renamed - the same operation as
        // the desktop's Rename with "rename the folder too". False with the
        // reason in the log when it cannot be done: a single-file torrent has
        // no folder of its own, and the new name may be taken.
        let s = session.clone();
        let plugin = name.to_owned();
        f.push(HostFn::new("rename_folder", 2..=2, move |a| {
            ok(match s.rename_folder(a.str(0)?, a.str(1)?, true) {
                Ok(_) => true,
                Err(err) => {
                    tracing::warn!(target: "plugin", "{plugin}: rename_folder: {err}");
                    false
                }
            })
        }));
    }

    if has(Permission::Labels) {
        // Ids are i32 in the label table. Out of range means a label that
        // cannot exist, so it clears rather than truncating into some
        // unrelated label's id.
        let s = session.clone();
        f.push(HostFn::new("set_label", 2..=2, move |a| {
            s.set_label(a.str(0)?, i32::try_from(a.int(1)?).ok());
            ok(())
        }));
        let s = session.clone();
        f.push(HostFn::new("clear_label", 1..=1, move |a| {
            s.set_label(a.str(0)?, None);
            ok(())
        }));

        // Made on purpose, by name, and handing back the id. An existing
        // label is returned rather than duplicated, so a plugin can call this
        // every time it starts without filling the list.
        let (s, c) = (session.clone(), cfg.clone());
        f.push(HostFn::new("create_label", 1..=1, move |a| {
            let wanted = a.str(0)?.trim();
            if wanted.is_empty() {
                return Err(String::from("create_label: a label needs a name"));
            }
            if let Some(id) = s.label_id(wanted) {
                return ok(id);
            }
            let mut label: crate::core::configuration::Label =
                serde_json::from_value(json!({ "name": wanted })).map_err(|e| e.to_string())?;
            label.id = -1;
            c.upsert_label(&label);
            ok(s.label_id(wanted))
        }));

        // Clears the label from every torrent that carries it first - see
        // `Configuration::delete_label`.
        let c = cfg.clone();
        f.push(HostFn::new("delete_label", 1..=1, move |a| {
            if let Ok(id) = i32::try_from(a.int(0)?) {
                c.delete_label(id);
            }
            ok(())
        }));
    }

    if has(Permission::Add) {
        let s = session.clone();
        f.push(HostFn::new("add_magnet", 1..=2, move |a| {
            let save_path = if a.len() == 2 { Some(a.str(1)?) } else { None };
            ok(add_started(&s, AddTorrentSource::MagnetUri(a.str(0)?.to_owned()), save_path))
        }));

        // The other half of http_get: a plugin that fetched a .torrent itself
        // - because it needed a header, a cookie or a POST that
        // add_torrent_url cannot make - had nowhere to put the bytes.
        let s = session.clone();
        f.push(HostFn::new("add_torrent_file", 1..=2, move |a| {
            let Some(bytes) = decode_base64(a.str(0)?) else {
                return ok(false);
            };
            let save_path = if a.len() == 2 { Some(a.str(1)?) } else { None };
            add_started(&s, AddTorrentSource::TorrentFileBytes(bytes), save_path);
            ok(true)
        }));
    }

    // ---- a search engine -----------------------------------------------------
    // Offered in the Search window. `on_search(query, category)` is called
    // when someone searches; the rows go back through `search_results`, as
    // many times as the site has pages, and its answer says whether to go on.
    // A plugin that asks several sites offers each as an engine of its own
    // with `search_engines`, and `on_search` gets the one asked third.
    if has(Permission::Search) {
        let strings = |l: &[Value]| -> Vec<String> { l.iter().filter_map(|c| c.as_str().map(str::to_owned)).collect() };
        let plugin = name.to_owned();
        f.push(HostFn::new("search_engine", 1..=2, move |a| {
            let title = short_text(a.str(0)?);
            let categories = if a.len() == 2 { strings(a.list(1)?) } else { Vec::new() };
            super::search::register(&plugin, vec![(String::new(), title, categories)]);
            ok(())
        }));
        let plugin = name.to_owned();
        f.push(HostFn::new("search_engines", 1..=1, move |a| {
            let mut offered = Vec::new();
            for engine in a.list(0)? {
                let id = engine["id"].as_str().unwrap_or_default();
                // The id goes into `plugin/id`, which a `/` would make ambiguous.
                if id.is_empty() || id.contains('/') {
                    return Err(format!("search_engines: each engine needs an id without a '/', not {engine}"));
                }
                let title = short_text(engine["title"].as_str().unwrap_or_default());
                let categories = match &engine["categories"] {
                    // An empty Lua table arrives as `{}`: it is an empty list.
                    Value::Null => Vec::new(),
                    Value::Object(m) if m.is_empty() => Vec::new(),
                    Value::Array(l) => strings(l),
                    _ => return Err(format!("search_engines: categories must be a list, in {engine}")),
                };
                offered.push((short_text(id), title, categories));
            }
            super::search::register(&plugin, offered);
            ok(())
        }));
        let plugin = name.to_owned();
        f.push(HostFn::new("search_results", 1..=1, move |a| {
            let hits = a.list(0)?.iter().filter(|r| r.is_object()).filter_map(search_hit).collect();
            ok(super::search::add_results(&plugin, hits))
        }));
    }

    // ---- the transfer rates -------------------------------------------------
    // The one slice of the settings a plugin may write. Not the save path, the
    // proxy or the network kill switch - those would be privilege escalation
    // wearing a convenience hat - only the limits the turtle button and the
    // speed tab already let anyone at the keyboard change. KB/s, as everywhere
    // else the limits are set; 0 is unlimited. The session reads these every
    // second, so a change applies without anything else being told.
    if has(Permission::Speed) {
        let c = cfg.clone();
        f.push(HostFn::new("set_speed_limits", 2..=2, move |a| {
            let (down, up) = (a.int(0)?.clamp(0, RATE_MAX), a.int(1)?.clamp(0, RATE_MAX));
            c.set("libtorrent.download_rate_limit", &down);
            c.set("libtorrent.enable_download_rate_limit", &(down > 0));
            c.set("libtorrent.upload_rate_limit", &up);
            c.set("libtorrent.enable_upload_rate_limit", &(up > 0));
            ok(())
        }));
        let c = cfg.clone();
        f.push(HostFn::new("set_alt_speed_limits", 2..=2, move |a| {
            c.set("speed.alt_download_rate", &a.int(0)?.clamp(0, RATE_MAX));
            c.set("speed.alt_upload_rate", &a.int(1)?.clamp(0, RATE_MAX));
            ok(())
        }));
        // The manual switch only, as the turtle button: the schedule can turn
        // the alternative limits on by itself, and this does not fight it.
        let c = cfg.clone();
        f.push(HostFn::new("set_alt_speed", 1..=1, move |a| {
            c.set("speed.alt_enabled", &a.bool(0)?);
            ok(())
        }));
    }

    // ---- running a program --------------------------------------------------
    // Gated by `execute`, which is the permission that hands over the account
    // rather than bounding what a script does to the session. See the note on
    // Permission::Execute.
    if has(Permission::Execute) {
        let plugin = name.to_owned();
        f.push(HostFn::new("run", 1..=2, move |a| {
            let program = a.str(0)?;
            let argv: Vec<String> = if a.len() == 2 {
                a.list(1)?.iter().map(as_text).collect()
            } else {
                Vec::new()
            };
            ok(run_program(&plugin, program, &argv))
        }));

        // Hand something to whatever the desktop opens it with - a URL, a
        // playlist, a folder. Separate from `run` because it names no program:
        // the association is the user's, already made, and this is how a
        // plugin reaches "the player they chose" without being told which.
        let plugin = name.to_owned();
        f.push(HostFn::new("open", 1..=1, move |a| {
            let target = a.str(0)?;
            tracing::info!(target: "plugin", "{plugin} opens {target:?}");
            ok(crate::core::utils::open_target(target))
        }));
    }

    // ---- telling the user something -------------------------------------------
    // A desktop notification, the same channel a finished download uses. No-op
    // where the platform has none.
    if has(Permission::Notify) {
        f.push(HostFn::new("notify", 2..=2, |a| {
            crate::core::toast::download_complete(a.str(0)?, a.str(1)?);
            ok(())
        }));
    }

    // ---- reaching the network ---------------------------------------------
    // The permission a feed reader needs, and the one that turns `read` into
    // exfiltration: a plugin holding both can post your torrent list anywhere.
    // That pairing is why the approval prompt lists every permission together
    // rather than asking about them one at a time.
    //
    // The client is built ONCE, from the settings, so every plugin request
    // takes whatever route the proxy setting says. If it cannot be built the
    // network functions are simply not registered - the same fail-closed shape
    // permissions use, and better than handing out a client that silently goes
    // direct on a setup where that is the one thing not to do.
    if has(Permission::Network) {
        network_functions(&mut f, session, cfg, name, has(Permission::Add));
    }

    // ---- remembering something between runs ---------------------------------
    // Namespaced by plugin name and never by a name the script supplies, so
    // one plugin cannot read or overwrite another's store.
    if has(Permission::Data) {
        let (c, key) = (cfg.clone(), store_key(name));
        f.push(HostFn::new("data_get", 1..=1, move |a| {
            ok(read_store(&c, &key).remove(a.str(0)?))
        }));
        // False when the store is full rather than throwing: a plugin that
        // has filled it should be able to notice and prune, and a throw here
        // would abort whatever handler was midway through.
        let (c, key) = (cfg.clone(), store_key(name));
        f.push(HostFn::new("data_set", 2..=2, move |a| {
            ok(store_set(&c, &key, a.str(0)?, &a.text(1)?))
        }));
        let (c, key) = (cfg.clone(), store_key(name));
        f.push(HostFn::new("data_remove", 1..=1, move |a| {
            let mut store = read_store(&c, &key);
            store.remove(a.str(0)?);
            c.set_persistent(&key, &serde_json::to_string(&store).unwrap_or_default());
            ok(())
        }));
        let (c, key) = (cfg.clone(), store_key(name));
        f.push(HostFn::new("data_keys", 0..=0, move |_| {
            ok(read_store(&c, &key).into_keys().collect::<Vec<_>>())
        }));
    }

    if has(Permission::Ui) {
        ui_functions(&mut f, name);
    }

    // ponytail: still no `read_file()` / `write_file()`. `run()` and `open()`
    // exist, but only behind the `execute` permission, which hands over the
    // account outright; file access would put the same hole in every plugin
    // that merely reads the session. Nothing asked for so far has needed it -
    // a plugin that wants to keep something has `data_set`, and one that wants
    // a file has `add_torrent_url`.
    f
}

/// Everything `read` grants: the torrents, their detail, and the session's
/// own numbers.
fn read_functions(f: &mut Vec<HostFn>, session: &Arc<Session>, cfg: &Arc<Configuration>) {
    let s = session.clone();
    f.push(HostFn::new("torrents", 0..=0, move |_| {
        ok(s.torrents(&s.label_names()).iter().map(torrent_value).collect::<Vec<_>>())
    }));

    // A map or nothing, rather than an error: a plugin asking about a torrent
    // that just vanished is ordinary, not something worth aborting over.
    let s = session.clone();
    f.push(HostFn::new("torrent", 1..=1, move |a| {
        Ok(s.torrent(a.str(0)?).as_ref().map(torrent_value).unwrap_or(Value::Null))
    }));

    let s = session.clone();
    f.push(HostFn::new("exists", 1..=1, move |a| ok(s.exists(a.str(0)?))));

    // Per-torrent detail: the same rows the web API serves, so the two cannot
    // drift apart. A plugin that could see a torrent but not its files was
    // reading half a record.
    let s = session.clone();
    f.push(HostFn::new("files", 1..=1, move |a| ok(crate::webui::file_rows(&s, a.str(0)?))));
    let s = session.clone();
    f.push(HostFn::new("peers", 1..=1, move |a| ok(s.peers(a.str(0)?))));

    let s = session.clone();
    f.push(HostFn::new("trackers", 1..=1, move |a| {
        let rows: Vec<Value> = s
            .tracker_tiers(a.str(0)?)
            .into_iter()
            .enumerate()
            .flat_map(|(tier, urls)| urls.into_iter().map(move |url| json!({ "url": url, "tier": tier })))
            .collect();
        ok(rows)
    }));

    // Nothing, not a sentinel, for "no override": that and "a limit of zero"
    // are different answers and -1 would conflate them.
    let s = session.clone();
    f.push(HostFn::new("share_limits", 1..=1, move |a| {
        let (ratio, minutes) = s.share_overrides(a.str(0)?);
        ok(json!({ "ratio": ratio, "seed_minutes": minutes }))
    }));

    let s = session.clone();
    f.push(HostFn::new("magnet_uri", 1..=1, move |a| {
        let hash = a.str(0)?;
        ok(match s.torrent(hash) {
            Some(t) => s.magnet_uri(hash, &t.name),
            None => String::new(),
        })
    }));

    // A URL a media player can open, for one file, carrying a capability
    // token rather than the web interface's password - which a plugin has no
    // way to read and should not be given. Empty when the web interface is
    // switched off: there is no server to stream from, and a plugin should say
    // so rather than launch a player at nothing.
    let c = cfg.clone();
    f.push(HostFn::new("stream_url", 2..=2, move |a| {
        let hash = a.str(0)?;
        let Ok(index) = usize::try_from(a.int(1)?) else {
            return ok("");
        };
        let wc = crate::webui::WebConfig::load(&c);
        if !wc.enabled {
            return ok("");
        }
        let Some(token) = crate::webui::streamtoken::issue_live(hash, index) else {
            return ok("");
        };
        // Loopback and the scheme the server is actually using. A plugin runs
        // on the same machine as the server, so the LAN address is never the
        // right answer here and would only break when it changed.
        let scheme = match wc.tls {
            crate::webui::TlsMode::Off => "http",
            _ => "https",
        };
        ok(format!(
            "{scheme}://127.0.0.1:{}/api/torrents/{hash}/files/{index}/stream?token={token}",
            wc.port
        ))
    }));

    let s = session.clone();
    f.push(HostFn::new("dht_nodes", 0..=0, move |_| ok(s.dht_nodes().unwrap_or(0))));
    let s = session.clone();
    f.push(HostFn::new("listen_port", 0..=0, move |_| ok(s.listen_port().unwrap_or(0))));
    let s = session.clone();
    f.push(HostFn::new("session_rates", 0..=0, move |_| {
        let (down, up) = s.session_rates();
        ok(json!({ "download": down, "upload": up }))
    }));

    // The labels there are, so a plugin can find an id - or learn that the
    // name it wants is not there yet.
    let c = cfg.clone();
    f.push(HostFn::new("labels", 0..=0, move |_| {
        ok(c.get_labels()
            .into_iter()
            .map(|l| json!({ "id": l.id, "name": l.name }))
            .collect::<Vec<_>>())
    }));

    // Free bytes on the disk a torrent is saved to, or nothing when that
    // cannot be told - which a plugin must treat as "do not know", not as
    // "full": pausing everything because a stat failed would be worse than the
    // disk filling.
    let s = session.clone();
    f.push(HostFn::new("free_space", 1..=1, move |a| {
        let free = s
            .torrent(a.str(0)?)
            .and_then(|t| crate::core::utils::disk_space(std::path::Path::new(&t.save_path)))
            .map(|(free, _total)| free);
        ok(free)
    }));

    // How much of each slice of the torrent is here, as the details panel
    // draws it: `columns` numbers from 0 to 255 for what is verified, and as
    // many for what is being fetched right now.
    let s = session.clone();
    f.push(HostFn::new("piece_map", 2..=2, move |a| {
        let columns = a.int(1)?.clamp(1, PIECE_COLUMNS_MAX) as usize;
        let map = s.piece_map(a.str(0)?, columns);
        ok(json!({ "have": map.have, "inflight": map.inflight }))
    }));

    // The limits as they stand, in KB/s, 0 for unlimited. Reading them needs
    // only `read`: they are on the status bar for anyone to see. Changing them
    // is `speed`.
    let c = cfg.clone();
    f.push(HostFn::new("speed_limits", 0..=0, move |_| {
        let limit = |enabled: &str, key: &str| {
            if c.get_bool(enabled) { c.get_int(key).unwrap_or(0).max(0) } else { 0 }
        };
        ok(json!({
            "download": limit("libtorrent.enable_download_rate_limit", "libtorrent.download_rate_limit"),
            "upload": limit("libtorrent.enable_upload_rate_limit", "libtorrent.upload_rate_limit"),
            "alt_download": c.get_int("speed.alt_download_rate").unwrap_or(0).max(0),
            "alt_upload": c.get_int("speed.alt_upload_rate").unwrap_or(0).max(0),
            // The manual switch, and whether the alternative limits are in
            // force right now - which the schedule can also make true.
            "alt_speed": c.get_bool("speed.alt_enabled"),
            "alt_active": crate::bittorrent::limits::alt_speed_active(&c, chrono::Local::now()),
        }))
    }));
}

/// `http_get`, `http_request`, `resolve_magnet`, and - with `add` as well -
/// `add_torrent_url`.
fn network_functions(
    f: &mut Vec<HostFn>,
    session: &Arc<Session>,
    cfg: &Arc<Configuration>,
    name: &str,
    add: bool,
) {
    let http = match crate::core::http::client(cfg) {
        Ok(client) => client,
        Err(err) => {
            tracing::error!("plugin {name}: no HTTP client ({err}); network is unavailable");
            return;
        }
    };

    let (handle, client) = (session.handle(), http.clone());
    f.push(HostFn::new("http_get", 1..=1, move |a| ok(http_value(&handle, &client, a.str(0)?))));

    // `http_get` with a method, headers and a body: an API that wants its
    // token in a header, a login that is a POST, a site that turns away a
    // client with no User-Agent. The same address check, deadline, ceiling
    // and proxy as `http_get`, under the same permission.
    let (handle, client) = (session.handle(), http.clone());
    f.push(HostFn::new("http_request", 1..=1, move |a| http_request_value(&handle, &client, a.get(0))));

    // What a magnet link would add, without adding it: its name, size and
    // files, or nothing if no peer sent the metadata in time. Under `network`
    // because finding out means asking the swarm, which tells the swarm.
    let s = session.clone();
    f.push(HostFn::new("resolve_magnet", 1..=1, move |a| Ok(resolve_magnet(&s, a.str(0)?))));

    // Both permissions, because it is both actions: fetch bytes from a server
    // and then add them to the session. Feeds that list `.torrent` files
    // rather than magnet links are the ordinary case, and handing a script raw
    // torrent bytes to pass straight back would buy nothing.
    if !add {
        return;
    }
    let (handle, s, client) = (session.handle(), session.clone(), http);
    f.push(HostFn::new("add_torrent_url", 1..=2, move |a| {
        let url = a.str(0)?;
        // A folder, or a map - so a script can say `paused` and `label`
        // without also having to say `save_path`.
        let opts = match a.get(1) {
            Value::Null => AddOptions::default(),
            Value::String(path) => AddOptions {
                save_path: Some(path.clone()),
                ..Default::default()
            },
            map @ Value::Object(_) => {
                let text = |key: &str| Some(text_field(map, key)).filter(|v| !v.is_empty());
                AddOptions {
                    save_path: text("save_path"),
                    // A checkbox arrives as "1" or "", so non-empty is the rule
                    // - but "0" and "false" are read as off too, because a
                    // script that sends either plainly means off and the
                    // literal reading would be the opposite. A real boolean is
                    // what it says.
                    paused: match map.get("paused") {
                        Some(Value::Bool(b)) => *b,
                        _ => matches!(
                            text_field(map, "paused").as_str(),
                            v if !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false")
                        ),
                    },
                    label: text("label"),
                }
            }
            _ => return Err(a.wrong(1, "a folder or a map of options")),
        };
        ok(add_url(&handle, &client, &s, url, opts))
    }));
}

/// A window of its own: setters, not a layout. The plugin says what goes in
/// the list and the client decides how it looks, so a plugin window cannot
/// drift away from the rest of the application or be made to imitate part of
/// it.
///
/// Every one of these draws nothing in a headless run. A plugin written for
/// the desktop should degrade to doing nothing visible on a server, not fail
/// on its first line.
fn ui_functions(f: &mut Vec<HostFn>, name: &str) {
    setter(f, name, "ui_window", |a, _| Ok(a.str(0)?.to_owned()), |w, v| w.title = v);
    setter(f, name, "ui_status", |a, _| a.text(0), |w, v| w.status = v);

    // Empty placeholder means no field, so a plugin that never calls this
    // gets a window with no input rather than an unlabelled box.
    setter(f, name, "ui_input", |a, _| Ok(a.str(0)?.to_owned()), |w, v| w.placeholder = v);
    setter(
        f,
        name,
        "ui_buttons",
        |a, _| {
            let buttons = a.list(0)?.iter().filter(|b| b.is_object());
            Ok(buttons.map(|b| (text_field(b, "id"), text_field(b, "label"))).collect())
        },
        |w, v| w.buttons = v,
    );
    setter(f, name, "ui_rows", |a, _| Ok(list(a.list(0)?)), |w, v| w.rows = v);

    // An optional upper list: the things the main list shows the contents OF
    // - feeds, categories, accounts. Empty restores the single-list window,
    // so a plugin that never calls this sees no change.
    setter(f, name, "ui_groups", |a, _| Ok(list(a.list(0)?)), |w, v| w.groups = v);

    // Declaring a window is not showing it: a plugin prepares one at load and
    // opens it when asked, so nothing appears on somebody's screen unbidden.
    let plugin = name.to_owned();
    f.push(HostFn::new("ui_show", 0..=0, move |_| {
        super::ui::show(&plugin);
        ok(())
    }));

    // Items on the file context menu in a torrent's details panel - the one
    // place a plugin reaches outside its own window. Items only: the plugin
    // says what to call it and gets told which file it was used on.
    setter(f, name, "ui_file_menu", |a, p| Ok(menu_values(p, a.list(0)?)), |w, v| w.file_menu = v);

    // A dropdown of the plugin's own in the main window's menu bar. Calling
    // this IS the declaration - a plugin that never calls it gets no menu.
    //
    // ONE menu per plugin, and that is structural rather than checked: this
    // overwrites the plugin's single entry, so calling it twice replaces the
    // menu instead of adding a second. There is no shape a script can pass
    // that produces two titles in the bar.
    let plugin = name.to_owned();
    f.push(HostFn::new("ui_menu", 2..=2, move |a| {
        let title = a.str(0)?.to_owned();
        let items = menu_values(&plugin, a.list(1)?);
        super::ui::update(&plugin, move |ui| {
            ui.menu_title = title;
            ui.menu_items = items;
        });
        ok(())
    }));

    // A form, in place of the lists, for the settings a single text field
    // cannot carry. Passing an empty list closes it - so a plugin needs one
    // call to open one and one to put it away, and the window never has to
    // guess which it meant.
    let plugin = name.to_owned();
    f.push(HostFn::new("ui_form", 3..=3, move |a| {
        let form_id = a.str(0)?.to_owned();
        let title = a.str(1)?.to_owned();
        let fields: Vec<super::ui::Field> = a
            .list(2)?
            .iter()
            .filter(|v| v.is_object())
            .map(|v| super::ui::Field {
                id: text_field(v, "id"),
                label: text_field(v, "label"),
                kind: match text_field(v, "kind").as_str() {
                    "" => String::from("text"),
                    other => other.to_owned(),
                },
                value: text_field(v, "value"),
                // Newline-separated, which is easy to build in Rhai - or a
                // list of strings, which is how a Lua table says it.
                options: match v.get("options") {
                    Some(Value::Array(items)) => items
                        .iter()
                        .filter_map(Value::as_str)
                        .filter(|o| !o.is_empty())
                        .map(str::to_owned)
                        .collect(),
                    _ => text_field(v, "options")
                        .lines()
                        .filter(|o| !o.is_empty())
                        .map(str::to_owned)
                        .collect(),
                },
                hint: text_field(v, "hint"),
                configure: v.get("configure").and_then(Value::as_bool).unwrap_or(false),
            })
            .collect();
        super::ui::update(&plugin, move |ui| {
            // An empty field list is the close, whatever id came with it: a
            // form with no controls is not a form.
            let closing = fields.is_empty();
            ui.form_id = if closing { String::new() } else { form_id };
            ui.form_title = if closing { String::new() } else { title };
            ui.fields = fields;
        });
        ok(())
    }));

    let plugin = name.to_owned();
    f.push(HostFn::new("ui_form_close", 0..=0, move |_| {
        super::ui::update(&plugin, move |ui| {
            ui.form_id = String::new();
            ui.form_title = String::new();
            ui.fields = Vec::new();
        });
        ok(())
    }));

    // Items on the torrent list's context menu. The click hands back every
    // selected torrent, so "send these three to my NAS" is one action.
    setter(f, name, "ui_torrent_menu", |a, p| Ok(menu_values(p, a.list(0)?)), |w, v| w.torrent_menu = v);

    // A short line in the status bar. Plain text, cut to one short line:
    // the bar belongs to the client and is shared.
    setter(f, name, "ui_status_bar", |a, _| Ok(short_text(&a.text(0)?)), |w, v| w.status_bar = v);

    // A section on the details panel's Plugins tab. Declaring it is what
    // makes `on_details(hash)` arrive whenever the panel shows a torrent;
    // `ui_details` answers.
    let plugin = name.to_owned();
    f.push(HostFn::new("ui_details_tab", 1..=1, move |a| {
        let title = short_text(a.str(0)?);
        super::ui::update(&plugin, move |ui| {
            if title.is_empty() {
                ui.details_hash.clear();
                ui.details_rows.clear();
            }
            ui.details_title = title;
        });
        ok(())
    }));
    let plugin = name.to_owned();
    f.push(HostFn::new("ui_details", 2..=2, move |a| {
        let hash = a.str(0)?.to_owned();
        let rows: Vec<(String, String)> = a
            .list(1)?
            .iter()
            .filter(|r| r.is_object())
            .take(DETAILS_ROWS_MAX)
            .map(|r| (short_text(&text_field(r, "label")), text_field(r, "value")))
            .collect();
        super::ui::update(&plugin, move |ui| {
            ui.details_hash = hash;
            ui.details_rows = rows;
        });
        ok(())
    }));

    // A column in the torrent list: a caption, then a text per torrent. The
    // values replace the plugin's previous ones whole, so a torrent left out
    // is a blank cell rather than a stale one.
    let plugin = name.to_owned();
    f.push(HostFn::new("ui_column", 1..=1, move |a| {
        let title = short_text(a.str(0)?);
        super::ui::update(&plugin, move |ui| {
            if title.is_empty() {
                ui.column_values.clear();
            }
            ui.column_title = title;
        });
        ok(())
    }));
    let plugin = name.to_owned();
    f.push(HostFn::new("ui_column_values", 1..=1, move |a| {
        let values: BTreeMap<String, String> = match a.get(0) {
            Value::Object(map) => map
                .iter()
                .take(COLUMN_VALUES_MAX)
                .map(|(hash, v)| (hash.clone(), short_text(&as_text(v))))
                .collect(),
            _ => return Err(a.wrong(0, "a map of info hash to text")),
        };
        super::ui::update(&plugin, move |ui| ui.column_values = values);
        ok(())
    }));

    // "This needs setting up before it will do anything useful", which is
    // what puts a Configure button on the plugin's row in Preferences. Not
    // inferred from having a window: plenty of useful windows are somewhere to
    // work rather than somewhere to configure.
    setter(f, name, "ui_configurable", |a, _| a.bool(0), |w, v| w.configurable = v);
}

/// A one-argument window setter: `read` the argument (it is given the
/// plugin's name too), then `store` it in the plugin's window.
fn setter<T: 'static>(
    f: &mut Vec<HostFn>,
    plugin: &str,
    name: &'static str,
    read: impl Fn(&Args, &str) -> Result<T, String> + 'static,
    store: fn(&mut super::ui::PluginUi, T),
) {
    let plugin = plugin.to_owned();
    f.push(HostFn::new(name, 1..=1, move |a| {
        let value = read(&a, &plugin)?;
        super::ui::update(&plugin, move |w| store(w, value));
        ok(())
    }));
}

/// One search result from what a script handed over: `name` and `link` are
/// required, the rest default. A size may be bytes or text such as "1.4 GB".
fn search_hit(row: &Value) -> Option<super::search::Hit> {
    let int = |key: &str| match row.get(key) {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    };
    let name = short_text(&text_field(row, "name"));
    let link = text_field(row, "link").trim().to_owned();
    // Kept by the host, outside the plugin's own memory limit, for up to
    // RESULTS_MAX rows: no row gets to be a megabyte. A magnet with every
    // tracker a site knows is a few kilobytes.
    if name.is_empty() || link.is_empty() || link.len() > LINK_MAX {
        return None;
    }
    let size = match row.get("size") {
        Some(Value::String(s)) => super::search::parse_size(s),
        _ => int("size").unwrap_or(-1),
    };
    Some(super::search::Hit {
        name,
        link,
        size,
        seeds: int("seeds").unwrap_or(-1),
        leechers: int("leechers").unwrap_or(-1),
        desc_link: Some(text_field(row, "desc_link").trim().to_owned())
            .filter(|l| l.len() <= LINK_MAX)
            .unwrap_or_default(),
        pub_date: int("pub_date").unwrap_or(0),
        ..Default::default()
    })
}

/// One short line of plugin text: line breaks flattened, and cut at
/// `SHORT_TEXT_MAX` characters with an ellipsis.
fn short_text(text: &str) -> String {
    let flat: String = text.trim().chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    if flat.chars().count() <= SHORT_TEXT_MAX {
        flat
    } else {
        flat.chars().take(SHORT_TEXT_MAX - 1).chain(std::iter::once('\u{2026}')).collect()
    }
}

/// Keep an icon to SVG path data, or reject it entirely.
///
/// The string is put straight into markup by the web interface, so the one
/// thing it must never contain is a tag. Angle brackets and ampersands have no
/// meaning in path data, which makes refusing them free rather than a
/// restriction - and refusing beats escaping, because an icon that arrives
/// looking like markup is a bug in the plugin, not a thing to render.
///
/// The length cap is for the drawing, not for safety: an icon is a 16x16 glyph,
/// and a path that long is a picture that will not read at that size.
fn sanitise_icon(path: &str) -> String {
    const MAX: usize = 2048;
    let refuse = path.len() > MAX
        || path.contains(['<', '>', '&', '"'])
        // Path data is numbers and single-letter commands. Anything else is
        // something other than an icon.
        || !path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " .,-+eE".contains(c));
    if refuse {
        String::new()
    } else {
        path.trim().to_owned()
    }
}

/// The compiled form of a pattern, from a small cache.
///
/// Cached because the obvious way to use these is inside a loop over a feed's
/// items, which would otherwise recompile the same pattern for every row.
///
/// `size_limit` bounds the compiled program: the default is generous, and a
/// plugin has no business building a megabyte of automaton. `dot_matches_new_line`
/// stays off, so `.` means what someone writing a rule against a one-line title
/// expects.
///
/// ponytail: a plain map with a cap and a clear-when-full, not an LRU. The
/// working set here is a handful of patterns from one plugin's rules; anything
/// cleverer would be more code than the thing it manages.
fn compiled(pattern: &str) -> Option<std::sync::Arc<regex::Regex>> {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    /// Beyond this many distinct patterns the cache is emptied rather than
    /// grown. A plugin cycling through hundreds of one-off patterns gets
    /// correctness and a recompile, which is the right trade for the rare case.
    const CACHE_MAX: usize = 64;
    /// Room for about ten `\w`s. Each is Unicode-aware and compiles to some
    /// 49 KiB, so the 64 KiB this once was refused `(\w+)=(\w+)` - silently,
    /// as "no match" - which is the first pattern anybody writes.
    const SIZE_LIMIT: usize = 512 * 1024;

    static CACHE: Mutex<BTreeMap<String, Option<Arc<regex::Regex>>>> = Mutex::new(BTreeMap::new());
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());

    if let Some(hit) = cache.get(pattern) {
        return hit.clone();
    }

    let built = regex::RegexBuilder::new(pattern)
        .size_limit(SIZE_LIMIT)
        .build();
    let entry = match built {
        Ok(re) => Some(Arc::new(re)),
        Err(err) => {
            // Once per distinct pattern, not once per call: this sits in a loop.
            tracing::warn!("plugin regex {pattern:?} did not compile: {err}");
            None
        }
    };

    if cache.len() >= CACHE_MAX {
        cache.clear();
    }
    cache.insert(pattern.to_owned(), entry.clone());
    entry
}

/// The regular-expression functions, on their own.
///
/// No permission: it is arithmetic on a string, with no way out to anything.
/// Safe to hand a pattern nobody vetted because of which engine this is. The
/// `regex` crate compiles to an automaton with no backtracking, so matching is
/// linear in the length of the subject and a pattern like `(a+)+$` - which
/// hangs a PCRE-style engine for the rest of the afternoon - simply runs. That
/// plus a size limit on the compiled program is what makes this a reasonable
/// thing to expose to a script. (Lua's own `string.find` patterns are NOT
/// that engine; see the note in `lua_host`.)
///
/// A pattern that will not compile logs once and reports "no match", rather
/// than throwing: a plugin author gets the reason in the log, and a running
/// feed rule does not take the plugin down with it.
pub(super) fn regex_functions() -> Vec<HostFn> {
    vec![
        HostFn::new("regex_match", 2..=2, |a| {
            let (pattern, text) = (a.str(0)?, a.str(1)?);
            ok(compiled(pattern).is_some_and(|re| re.is_match(text)))
        }),
        // The matched text, or "" when there is none. Distinguishing "no
        // match" from "matched empty" is not worth a second return value; a
        // pattern that can match empty is a pattern with nothing to extract.
        HostFn::new("regex_find", 2..=2, |a| {
            let (pattern, text) = (a.str(0)?, a.str(1)?);
            ok(compiled(pattern)
                .and_then(|re| re.find(text).map(|m| m.as_str().to_owned()))
                .unwrap_or_default())
        }),
        // Capture groups, in order, with group 0 (the whole match) first. An
        // unmatched optional group comes back as "" so the positions still
        // line up.
        HostFn::new("regex_captures", 2..=2, |a| {
            let (pattern, text) = (a.str(0)?, a.str(1)?);
            let groups: Vec<String> = compiled(pattern)
                .and_then(|re| {
                    re.captures(text).map(|found| {
                        found
                            .iter()
                            .map(|g| g.map_or(String::new(), |m| m.as_str().to_owned()))
                            .collect()
                    })
                })
                .unwrap_or_default();
            ok(groups)
        }),
    ]
}

/// One of a plugin's lists, from the maps it handed over.
///
/// A row that is not a map is dropped; a row missing a field gets an empty
/// one. Neither is worth throwing over - a blank line is a mistake the plugin
/// author can see, where an aborted handler is not.
fn list(rows: &[Value]) -> Vec<super::ui::Row> {
    rows.iter()
        .filter(|r| r.is_object())
        .map(|r| super::ui::Row {
            id: text_field(r, "id"),
            title: text_field(r, "title"),
            subtitle: text_field(r, "subtitle"),
            selected: r.get("selected").and_then(Value::as_bool).unwrap_or(false),
        })
        .collect()
}

/// A plugin's menu items, bounded.
///
/// A dropdown taller than the screen is not a menu, it is a way to cover the
/// window. Truncated rather than refused, so a plugin that miscounts still
/// works, and logged so its author finds out why the tail vanished.
fn menu_values(plugin: &str, items: &[Value]) -> Vec<(String, String)> {
    let mut items: Vec<(String, String)> = items
        .iter()
        .filter(|i| i.is_object())
        .map(|i| (text_field(i, "id"), text_field(i, "label")))
        .collect();
    if items.len() > MENU_ITEMS_MAX {
        tracing::warn!(
            target: "plugin",
            "{plugin}: a menu may have {MENU_ITEMS_MAX} items, {} were given - the rest are ignored",
            items.len()
        );
        items.truncate(MENU_ITEMS_MAX);
    }
    items
}

/// This plugin's corner of the settings database.
fn store_key(name: &str) -> String {
    format!("plugins.data.{name}")
}

/// The persistent_object table, not the settings table: `Configuration::set`
/// is an UPDATE against a row a migration created, and there is no migration
/// that can name a plugin nobody has written yet.
fn read_store(cfg: &Configuration, key: &str) -> std::collections::BTreeMap<String, String> {
    serde_json::from_str(&cfg.get_persistent(key).unwrap_or_default()).unwrap_or_default()
}

/// Write one key, refusing once the store is over its ceiling.
///
/// The refusal is the whole point, so this is a function rather than four
/// lines inside the closure: an over-full store that silently dropped writes
/// would look like a plugin bug for as long as it took someone to find this.
fn store_set(cfg: &Configuration, key: &str, k: &str, v: &str) -> bool {
    let mut store = read_store(cfg, key);
    store.insert(k.to_owned(), v.to_owned());
    let encoded = serde_json::to_string(&store).unwrap_or_default();
    if encoded.len() > DATA_LIMIT {
        return false;
    }
    cfg.set_persistent(key, &encoded);
    true
}

/// What a plugin sees from `http_get`: `{ ok, status, body, error }`.
///
/// A function rather than a closure body so a test can drive the same code the
/// engine does: it is the difference between checking that a feed is read and
/// checking that a feed is read *the way plugins read one*.
fn http_value(handle: &tokio::runtime::Handle, client: &reqwest::Client, url: &str) -> Value {
    let text = fetch_bytes(handle, client, url).and_then(|(status, bytes)| {
        String::from_utf8(bytes)
            .map(|body| (status, body))
            .map_err(|_| String::from("response was not valid UTF-8"))
    });
    let (ok, status, body, error) = match text {
        Ok((status, body)) => ((200..300).contains(&status), i64::from(status), body, String::new()),
        // An unreachable server is ordinary for a plugin polling the internet
        // on a timer, so it is a field to check rather than a script error
        // that kills the handler.
        Err(err) => (false, 0, String::new(), err),
    };
    json!({ "ok": ok, "status": status, "body": body, "error": error })
}

/// Reject anything that is not http(s) BEFORE it reaches the client.
///
/// `file://` is the one that matters: reqwest will not serve it, but this is
/// the boundary where "may contact servers" is defined, and defining it by
/// what a dependency happens not to support is how that stops being true.
fn checked_url(url: &str) -> Result<String, String> {
    let url = url.trim();
    let lower = url.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return Err(String::from("only http and https URLs can be fetched"));
    }
    if crate::webui::streamtoken::names_live(url) {
        return Err(String::from(STREAM_REFUSED));
    }
    Ok(url.to_owned())
}

const STREAM_REFUSED: &str = "a stream URL is for a player; a plugin cannot fetch it";

/// One HTTP GET, run on the session's runtime because the plugin thread is not
/// one and a second runtime for this would be absurd.
///
/// Capped in both directions - a deadline and a byte ceiling - because the URL
/// comes from a script and the script may have got it from a feed, which is to
/// say from a stranger.
pub(super) fn fetch_bytes(
    handle: &tokio::runtime::Handle,
    client: &reqwest::Client,
    url: &str,
) -> Result<(u16, Vec<u8>), String> {
    let request = Request { method: reqwest::Method::GET, url: url.to_owned(), headers: Vec::new(), body: None };
    send(handle, client, request).map(|(status, _, body)| (status, body))
}

/// What `http_request` asks for, checked: a method the list below allows,
/// header names and values HTTP can carry, a body within the same ceiling as
/// an answer.
struct Request {
    method: reqwest::Method,
    url: String,
    headers: Vec<(reqwest::header::HeaderName, reqwest::header::HeaderValue)>,
    body: Option<String>,
}

impl Request {
    /// `{ url, method, headers, body }` as a script wrote it. A mistake in it
    /// is the script's, so it is an error naming the field rather than a
    /// failed fetch to check for.
    fn from_value(v: &Value) -> Result<Self, String> {
        let wrong = |what: &str| format!("http_request: {what}");
        if !v.is_object() {
            return Err(wrong("argument 1 must be a map such as { url = \"https://...\" }"));
        }
        let url = text_field(v, "url");
        if url.is_empty() {
            return Err(wrong("url is missing"));
        }
        let method = match text_field(v, "method").to_ascii_uppercase().as_str() {
            "" | "GET" => reqwest::Method::GET,
            "POST" => reqwest::Method::POST,
            "PUT" => reqwest::Method::PUT,
            "PATCH" => reqwest::Method::PATCH,
            "DELETE" => reqwest::Method::DELETE,
            "HEAD" => reqwest::Method::HEAD,
            other => return Err(wrong(&format!("method {other:?} is not GET, POST, PUT, PATCH, DELETE or HEAD"))),
        };
        let mut headers = Vec::new();
        match v.get("headers") {
            None | Some(Value::Null) => {}
            Some(Value::Array(a)) if a.is_empty() => {}
            Some(Value::Object(map)) => {
                for (name, value) in map {
                    let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                        .map_err(|_| wrong(&format!("{name:?} is not a header name")))?;
                    let value = reqwest::header::HeaderValue::from_str(&as_text(value))
                        .map_err(|_| wrong(&format!("the {name} header has a character a header cannot carry")))?;
                    headers.push((name, value));
                }
            }
            Some(_) => return Err(wrong("headers must be a map of name = value")),
        }
        let body = match v.get("body") {
            None | Some(Value::Null) => None,
            Some(b) => Some(as_text(b)),
        };
        if body.as_ref().is_some_and(|b| b.len() > HTTP_LIMIT) {
            return Err(wrong(&format!("body is larger than {HTTP_LIMIT} bytes")));
        }
        Ok(Self { method, url, headers, body })
    }
}

/// An answer: its status, its headers by name, and its body.
type Answer = (u16, Vec<(String, String)>, Vec<u8>);

/// One HTTP request, answered.
fn send(handle: &tokio::runtime::Handle, client: &reqwest::Client, request: Request) -> Result<Answer, String> {
    let url = checked_url(&request.url)?;
    // Cloned in rather than built here: this is the client core::http made,
    // which already carries the proxy setting. Building one at the call site
    // is how the leak happened the first time.
    let client = client.clone();

    handle.block_on(async move {
        let mut builder = client.request(request.method, &url).timeout(HTTP_TIMEOUT);
        for (name, value) in request.headers {
            builder = builder.header(name, value);
        }
        if let Some(body) = request.body {
            builder = builder.body(body);
        }
        let mut response = builder.send().await.map_err(|e| crate::core::http::describe(&e))?;
        // Also where a redirect ended up: a server of the plugin's own can
        // send it back to the stream URL it was given.
        if crate::webui::streamtoken::names_live(response.url().as_str()) {
            return Err(String::from(STREAM_REFUSED));
        }
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .map(|(name, value)| (name.as_str().to_owned(), String::from_utf8_lossy(value.as_bytes()).into_owned()))
            .collect();

        // Streamed rather than `.bytes()`, so an endless response is cut off
        // at the ceiling instead of being buffered whole and then measured.
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
            if body.len() + chunk.len() > HTTP_LIMIT {
                return Err(format!("response is larger than {HTTP_LIMIT} bytes"));
            }
            body.extend_from_slice(&chunk);
        }
        Ok((status, headers, body))
    })
}

/// What a plugin sees from `http_request`: `http_get`'s `{ ok, status, body,
/// error }` and the answer's `headers`, names in lower case. A header sent
/// more than once - `set-cookie`, usually - has its values on separate lines.
pub(super) fn http_request_value(handle: &tokio::runtime::Handle, client: &reqwest::Client, options: &Value) -> Result<Value, String> {
    let request = Request::from_value(options)?;
    let answer = send(handle, client, request).and_then(|(status, headers, bytes)| {
        String::from_utf8(bytes)
            .map(|body| (status, headers, body))
            .map_err(|_| String::from("response was not valid UTF-8"))
    });
    Ok(match answer {
        Ok((status, headers, body)) => {
            let mut joined = serde_json::Map::new();
            for (name, value) in headers {
                match joined.get_mut(&name) {
                    Some(Value::String(seen)) => {
                        seen.push('\n');
                        seen.push_str(&value);
                    }
                    _ => {
                        joined.insert(name, Value::String(value));
                    }
                }
            }
            json!({ "ok": (200..300).contains(&status), "status": status, "body": body, "error": "", "headers": joined })
        }
        Err(err) => json!({ "ok": false, "status": 0, "body": "", "error": err, "headers": {} }),
    })
}

/// A magnet link's metadata, fetched the way the Add dialog previews one, as
/// `{ name, size, files: [{ index, path, size }] }` - or null when no peer
/// sent it within `HTTP_TIMEOUT`.
///
/// ponytail: the plugin thread waits, polling the slot. A plugin resolving a
/// dead magnet holds up every other plugin for the timeout - the same ceiling
/// `http_get` already has, and the reason the timeout is that and no longer.
fn resolve_magnet(session: &Session, uri: &str) -> Value {
    use crate::bittorrent::session::MagnetOutcome;
    if !uri.trim().to_ascii_lowercase().starts_with("magnet:") {
        return Value::Null;
    }
    let slot = Arc::new(std::sync::Mutex::new(Vec::new()));
    let task = session.resolve_magnet(uri.trim().to_owned(), slot.clone());
    let deadline = std::time::Instant::now() + HTTP_TIMEOUT;
    let outcome = loop {
        if let Some(outcome) = slot.lock().unwrap_or_else(|e| e.into_inner()).pop() {
            break outcome;
        }
        if std::time::Instant::now() >= deadline {
            task.abort();
            return Value::Null;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let MagnetOutcome::Resolved { bytes, .. } = outcome else {
        return Value::Null;
    };
    match crate::ui::torrentfile::parse(&bytes) {
        Ok(t) => json!({
            "name": t.name,
            "size": t.total_size,
            // Padding is an alignment artifact, not a file.
            "files": t.files.into_iter().filter(|f| !f.padding).map(|f| json!({
                "index": f.index,
                "path": f.path,
                "size": f.size,
            })).collect::<Vec<_>>(),
        }),
        Err(_) => Value::Null,
    }
}

/// What a script may say about a torrent it is adding.
///
/// A struct rather than four more `add_torrent_url` overloads: the next option
/// after these would need eight, and a script naming what it means is easier
/// to read than one counting arguments.
#[derive(Default)]
pub struct AddOptions {
    pub save_path: Option<String>,
    /// Added paused. `false` - starting straight away - is the default,
    /// because that is what "add this torrent" means to everyone who has not
    /// asked for otherwise.
    pub paused: bool,
    /// A label BY NAME. Names rather than ids because a script has no way to
    /// learn an id. Looked up, never created - a plugin should not be able to
    /// fill somebody's label list by getting a rule wrong.
    pub label: Option<String>,
}

/// Start `program` for a plugin, detached, and say whether it started.
fn run_program(plugin: &str, program: &str, argv: &[String]) -> bool {
    // Logged before it starts, at info, so what a plugin ran is in the same
    // file as everything else it did. A plugin that runs something it should
    // not is then findable after the fact, which is the only control left
    // once the program is someone else's.
    if argv.is_empty() {
        tracing::info!(target: "plugin", "{plugin} runs {program:?}");
    } else {
        tracing::info!(target: "plugin", "{plugin} runs {program:?} with {argv:?}");
    }

    // No shell: the program and its arguments are passed as they are. Nothing
    // here builds a command line out of a string, so nothing a torrent or a
    // feed can say becomes part of a command.
    //
    // Not waited on, deliberately: a media player runs for hours and the
    // plugin thread is not going to sit behind it. The child is the user's
    // problem from here.
    std::process::Command::new(program)
        .args(argv)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .inspect_err(|e| {
            tracing::warn!(target: "plugin", "{plugin} could not run {program:?}: {e}");
        })
        .is_ok()
}

/// Add with the session's defaults - started, every file wanted - at
/// `save_path`, or at the default save path when that is `None`.
fn add_started(session: &Session, source: AddTorrentSource, save_path: Option<&str>) -> bool {
    session.add_torrent(
        source,
        crate::bittorrent::session::AddParams {
            save_path: save_path.map(str::to_string),
            start_torrent: true,
            ..Default::default()
        },
    )
}

/// Add whatever a feed pointed at: a magnet link as-is, anything else fetched
/// first and added as torrent bytes.
pub(super) fn add_url(
    handle: &tokio::runtime::Handle,
    client: &reqwest::Client,
    session: &Session,
    url: &str,
    opts: AddOptions,
) -> bool {
    let params = crate::bittorrent::session::AddParams {
        save_path: opts.save_path,
        start_torrent: !opts.paused,
        only_files: None,
        // Looked up, never created: a rule naming a label that does not
        // exist gets no label rather than a new one nobody asked for.
        label_id: opts.label.as_deref().and_then(|name| {
            let id = session.label_id(name);
            if id.is_none() {
                tracing::warn!(target: "plugin", "add_torrent_url: no label named {name:?}");
            }
            id
        }),
        ..Default::default()
    };

    if url.trim().to_ascii_lowercase().starts_with("magnet:") {
        session.add_torrent(
            crate::bittorrent::session::AddTorrentSource::MagnetUri(url.trim().to_owned()),
            params,
        );
        return true;
    }

    match fetch_bytes(handle, client, url) {
        Ok((status, bytes)) if (200..300).contains(&status) => {
            session.add_torrent(
                crate::bittorrent::session::AddTorrentSource::TorrentFileBytes(bytes),
                params,
            );
            true
        }
        Ok((status, _)) => {
            tracing::warn!(target: "plugin", "add_torrent_url: {url} returned {status}");
            false
        }
        Err(err) => {
            tracing::warn!(target: "plugin", "add_torrent_url: {url}: {err}");
            false
        }
    }
}

/// XML as nested maps: `{ tag, attrs, text, children }`.
///
/// Deliberately not a full document model - no namespaces, no comments, no
/// processing instructions. It is enough to walk an RSS or Atom feed, which is
/// what a plugin asking for this is doing.
pub(super) fn xml_value(text: &str) -> Option<Value> {
    use quick_xml::events::Event;

    // Text is NOT trimmed as it is read. quick-xml reports `&amp;` as its own
    // event, so trimming here would eat the real spaces on either side of an
    // entity and turn "Ubuntu 24.04 &amp; friends" into "Ubuntu 24.04friends".
    // Each element's text is trimmed once, whole, in `finish`.
    let mut reader = quick_xml::Reader::from_str(text);

    // A stack of part-built elements: the element's own fields, and the
    // children collected for it so far.
    let mut stack: Vec<(serde_json::Map<String, Value>, Vec<Value>)> = Vec::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                if stack.len() >= XML_DEPTH {
                    return None;
                }
                stack.push((new_element(&e), Vec::new()));
            }
            Ok(Event::Empty(e)) => {
                let element = finish(new_element(&e), Vec::new());
                match stack.last_mut() {
                    Some((_, children)) => children.push(element),
                    None => return Some(element),
                }
            }
            Ok(Event::End(_)) => {
                let (map, children) = stack.pop()?;
                let done = finish(map, children);
                match stack.last_mut() {
                    Some((_, children)) => children.push(done),
                    // Closing the outermost element: that is the whole
                    // document, and anything after it is not our problem.
                    None => return Some(done),
                }
            }
            // Literal: anything escaped arrived as a GeneralRef instead.
            Ok(Event::Text(e)) => append_text(&mut stack, &e),
            // `&amp;`, `&#38;`, `&#x26;`. An entity nobody defined is put back
            // as it was written rather than dropped - a title with a stray
            // ampersand should look wrong, not look shorter.
            Ok(Event::GeneralRef(e)) => append_text(&mut stack, &resolve_entity(&e)),
            // CDATA is where feeds put the description, so dropping it would
            // make this useless for the exact job it exists for. Its content
            // is literal by definition, so it is decoded but not unescaped.
            Ok(Event::CData(e)) => append_text(&mut stack, &e),
            // EOF with the stack non-empty means tags were left unclosed.
            Ok(Event::Eof) => return None,
            Ok(_) => {}
            Err(_) => return None,
        }
    }
}

fn append_text(stack: &mut [(serde_json::Map<String, Value>, Vec<Value>)], text: &str) {
    let Some((current, _)) = stack.last_mut() else { return };
    if let Some(Value::String(existing)) = current.get_mut("text") {
        existing.push_str(text);
    }
}

/// One entity reference, as its name appears between `&` and `;`.
fn resolve_entity(name: &str) -> String {
    if let Some(digits) = name.strip_prefix("#") {
        let code = match digits.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok(),
            None => digits.parse::<u32>().ok(),
        };
        return match code.and_then(char::from_u32) {
            Some(c) => c.to_string(),
            None => format!("&{name};"),
        };
    }
    match quick_xml::escape::resolve_predefined_entity(name) {
        Some(text) => text.to_owned(),
        None => format!("&{name};"),
    }
}

/// Seal an element: fold its collected children in and hand back the map.
///
/// Where the text is trimmed - once, on the whole accumulated string, so the
/// indentation between child elements does not become an element's "text" and
/// the spaces around an entity survive.
fn finish(mut map: serde_json::Map<String, Value>, children: Vec<Value>) -> Value {
    let trimmed = map.get("text").and_then(Value::as_str).unwrap_or_default().trim().to_owned();
    map.insert("text".into(), Value::String(trimmed));
    map.insert("children".into(), Value::Array(children));
    Value::Object(map)
}

fn new_element(e: &quick_xml::events::BytesStart) -> serde_json::Map<String, Value> {
    let mut map = serde_json::Map::new();
    map.insert(
        "tag".into(),
        Value::String(e.local_name().as_ref().to_owned()),
    );
    let mut attrs = serde_json::Map::new();
    for attr in e.attributes().flatten() {
        let key = attr.key.local_name().as_ref().to_owned();
        // Implicit 1.0: feeds are 1.0 and the declaration is not read back
        // here, which is the assumption the specification makes anyway.
        let value = attr
            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
            .map(|v| v.into_owned())
            .unwrap_or_default();
        attrs.insert(key, Value::String(value));
    }
    map.insert("attrs".into(), Value::Object(attrs));
    map.insert("text".into(), Value::String(String::new()));
    map
}

/// A torrent as a plugin sees it.
///
/// Field names match the web API's JSON, so a plugin and a web client describe
/// the same torrent the same way. Every number is an ordinary integer or float
/// in the script - a size compares with `>` against a literal.
fn torrent_value(t: &crate::bittorrent::torrentstatus::TorrentStatus) -> Value {
    json!({
        "hash": t.info_hash,
        "name": t.name,
        "save_path": t.save_path,
        "label": t.label_name,
        "progress": t.progress as f64,
        "ratio": t.ratio as f64,
        "paused": t.paused,
        "error": t.error,
        "size": t.total_wanted,
        "remaining": t.total_wanted_remaining,
        "downloaded": t.all_time_download,
        "uploaded": t.all_time_upload,
        "download_rate": t.download_payload_rate,
        "upload_rate": t.upload_payload_rate,
        "peers": t.peers_current,
        "seeds": t.seeds_current,
        "queue_position": t.queue_position,
        "state": format!("{:?}", t.state),
    })
}

/// The Rhai-typed forms of the helpers above, which the tests below were
/// written against: a feed read through `parse_xml` and walked as Rhai maps is
/// exactly what a Rhai plugin does, so they keep asserting it that way.
#[cfg(test)]
mod rhai_shims {
    use rhai::{Array, Dynamic, Engine, Map};
    use serde_json::Value;

    pub(super) fn parse_xml(text: &str) -> Option<Dynamic> {
        super::xml_value(text).map(|v| rhai::serde::to_dynamic(&v).unwrap())
    }

    pub(super) fn http_get(handle: &tokio::runtime::Handle, client: &reqwest::Client, url: &str) -> Map {
        rhai::serde::to_dynamic(super::http_value(handle, client, url))
            .unwrap()
            .cast::<Map>()
    }

    pub(super) fn menu_items(plugin: &str, items: Array) -> Vec<(String, String)> {
        let values: Vec<Value> = items
            .iter()
            .map(|d| super::super::rhai_host::to_value(d).unwrap_or(Value::Null))
            .collect();
        super::menu_values(plugin, &values)
    }

    pub(super) fn field(map: &Map, key: &str) -> String {
        map.get(key)
            .and_then(|v| v.clone().into_string().ok())
            .unwrap_or_default()
    }

    pub(super) fn register_regex(engine: &mut Engine) {
        for f in super::regex_functions() {
            super::super::rhai_host::register_fn(engine, &f);
        }
    }
}
#[cfg(test)]
use rhai_shims::{field, http_get, menu_items, parse_xml, register_regex};
#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use rhai::{Array, Dynamic, Map};

    use super::*;

    #[test]
    fn a_plugin_log_line_is_bounded_in_length_and_rate() {
        assert_eq!(log_text("short"), "short");
        let long = "é".repeat(LOG_LINE * 3);
        let cut = log_text(&long);
        assert!(cut.chars().count() < LOG_LINE + 40 && cut.ends_with(" bytes)"), "{}", cut.len());
        // A fresh thread, so this test's budget is its own.
        std::thread::spawn(|| {
            let seen: Vec<_> = (0..LOG_LINES_PER_MINUTE + 5).map(|_| log_admit()).collect();
            assert!(seen[..LOG_LINES_PER_MINUTE as usize].iter().all(|s| *s == Some(true)));
            assert_eq!(seen[LOG_LINES_PER_MINUTE as usize], Some(false), "the first dropped line says so");
            assert!(seen[LOG_LINES_PER_MINUTE as usize + 1..].iter().all(|s| s.is_none()));
        })
        .join()
        .unwrap();
    }

    /// A plugin's icon is written straight into the web interface's markup, so
    /// the sanitiser is the only thing between a plugin and an injected tag.
    /// Real path data survives; anything that is not path data does not.
    #[test]
    fn an_icon_is_path_data_or_it_is_nothing() {
        // The shape every shipped icon in app.slint is written in.
        assert_eq!(
            sanitise_icon("M 4 2 L 17 10 L 4 18 Z"),
            "M 4 2 L 17 10 L 4 18 Z"
        );
        // Decimals, negatives and exponents are all legal in path data.
        assert_eq!(sanitise_icon("m -1.5 2e3 h 4"), "m -1.5 2e3 h 4");
        assert_eq!(sanitise_icon("  M 0 0  "), "M 0 0", "trimmed, not refused");

        // The whole point: markup cannot get through.
        for bad in [
            r#"<script>alert(1)</script>"#,
            r#""/><script>x</script>"#,
            "M 0 0 &amp;",
            "M 0 0 <",
        ] {
            assert_eq!(sanitise_icon(bad), "", "{bad:?} was not refused");
        }

        // Nor can anything that is simply not an icon.
        assert_eq!(sanitise_icon("url(http://example.com/x.png)"), "");
        assert_eq!(sanitise_icon(&"M 0 0 ".repeat(1000)), "", "over the cap");
    }

    /// `add_torrent_file` takes a string straight from a plugin, so the decoder
    /// has to answer "no" rather than panic or half-decode.
    #[test]
    fn base64_from_a_plugin_is_decoded_or_refused() {
        assert_eq!(decode_base64("aGVsbG8=").as_deref(), Some(&b"hello"[..]));
        // A real .torrent starts "d8:announce" - check a byte sequence, not just
        // a length, so a decoder that dropped every fourth byte would fail here.
        assert_eq!(decode_base64("ZDg6YW5ub3VuY2U=").as_deref(), Some(&b"d8:announce"[..]));
        // Whitespace around it is the shape a plugin builds by string
        // concatenation, and is not the plugin author's mistake.
        assert_eq!(decode_base64("  aGVsbG8=
").as_deref(), Some(&b"hello"[..]));
        // Unpadded is still unambiguous.
        assert_eq!(decode_base64("aGVsbG8").as_deref(), Some(&b"hello"[..]));

        assert_eq!(decode_base64("not base64!"), None);
        assert_eq!(decode_base64("aGVsbG8=extra!!"), None);
        assert_eq!(decode_base64(""), Some(Vec::new()), "empty decodes to nothing");
    }

    /// The `ui_*` calls every one of these tests wants to be silent about.
    ///
    /// A helper rather than three copies: a plugin that starts declaring a new
    /// surface should break one place, not each test in turn - which is
    /// exactly what adding `ui_menu` did.
    fn stub_surfaces(engine: &mut rhai::Engine) {
        engine.register_fn("os", || -> String { String::from("linux") });
        engine.register_fn("ui_window", |_: &str| {});
        engine.register_fn("ui_input", |_: &str| {});
        engine.register_fn("ui_buttons", |_: Array| {});
        engine.register_fn("ui_menu", |_: &str, _: Array| {});
        engine.register_fn("ui_groups", |_: Array| {});
        engine.register_fn("ui_configurable", |_: bool| {});
        engine.register_fn("ui_icon", |_: &str| {});
        engine.register_fn("ui_form", |_: &str, _: &str, _: Array| {});
        engine.register_fn("ui_form_close", || {});

        // `t` with no catalogue behind it. The key comes back, with the
        // arguments in brackets after it: `items_from(1, example.invalid)`.
        //
        // Deliberately NOT the real fallback, which substitutes into the
        // English string - these tests are about what the script does, and an
        // assertion on an English sentence has to be rewritten every time
        // somebody improves the wording. The key and its arguments are the
        // part that is actually behaviour.
        engine.register_fn("t", |key: &str| -> String { key.to_owned() });
        engine.register_fn("t", |key: &str, a: &str| -> String { format!("{key}({a})") });
        engine.register_fn("t", |key: &str, a: &str, b: &str| -> String {
            format!("{key}({a}, {b})")
        });

        // A fixed clock rather than the real one: a test that reads `now()`
        // wants an answer, not a different answer every run.
        engine.register_fn("now", || -> i64 { 1_760_000_000 });
        engine.register_fn("data_remove", |_: &str| {});
        engine.register_fn("ui_show", || {});
    }

    use super::super::tests::test_cfg;

    /// Walk to the first element with this tag, depth first.
    fn find(node: &Map, tag: &str) -> Option<Map> {
        if node.get("tag").and_then(|d| d.clone().into_string().ok()).as_deref() == Some(tag) {
            return Some(node.clone());
        }
        for child in node.get("children")?.clone().cast::<Array>() {
            if let Some(hit) = find(&child.cast::<Map>(), tag) {
                return Some(hit);
            }
        }
        None
    }

    fn text_of(node: &Map, tag: &str) -> String {
        find(node, tag)
            .and_then(|n| n.get("text").cloned())
            .and_then(|d| d.into_string().ok())
            .unwrap_or_default()
    }

    const FEED: &str = r#"<?xml version="1.0"?>
<rss version="2.0">
  <channel>
    <title>Example</title>
    <item>
      <title>Ubuntu 24.04 &amp; friends</title>
      <link>https://example.invalid/one.torrent</link>
      <pubDate>Mon, 01 Sep 2026 10:00:00 GMT</pubDate>
      <description><![CDATA[<b>seeded</b> & ready]]></description>
      <enclosure url="https://example.invalid/one.torrent" type="application/x-bittorrent"/>
    </item>
  </channel>
</rss>"#;

    /// A feed with two items, so a rule has something to reject as well as
    /// something to accept.
    const RULES_FEED: &str = r#"<?xml version="1.0"?>
<rss version="2.0">
  <channel>
    <item>
      <title>Ubuntu 24.04 Desktop amd64</title>
      <enclosure url="https://example.invalid/wanted.torrent"/>
    </item>
    <item>
      <title>Ubuntu 24.04 Desktop amd64 BETA</title>
      <enclosure url="https://example.invalid/beta.torrent"/>
    </item>
    <item>
      <title>Fedora 41 Workstation</title>
      <enclosure url="https://example.invalid/fedora.torrent"/>
    </item>
  </channel>
</rss>"#;

    /// The auto-downloader: rules pick items out of a feed on their own.
    ///
    /// This is the part of the plugin with somewhere to go wrong. "must
    /// contain" has to require every term, "must not contain" has to reject on
    /// any of them, and an item that has already been taken must not come back
    /// on the next sweep - which is what the `seen` list is for and what a feed
    /// re-read would otherwise undo.
    /// The store the RSS plugin's `data_get`/`data_set` read and write in these
    /// tests.
    type Store = Arc<Mutex<std::collections::BTreeMap<String, String>>>;

    /// An engine wired the way the RSS auto-download tests need it: the
    /// plugin's UI surfaces stubbed out, its key-value store backed by `store`,
    /// and `http_get` answering with `RULES_FEED`.
    ///
    /// `add_torrent_url` is deliberately NOT registered - what each test does
    /// with a matched link is the thing it is testing.
    fn feed_engine(store: &Store) -> rhai::Engine {
        let mut engine = rhai::Engine::new();
        crate::plugins::rhai_host::apply_limits(&mut engine);
        engine.register_fn("log", |_: &str| {});
        engine.register_fn("notify", |_: &str, _: &str| {});
        engine.register_fn("ui_status", |_: &str| {});
        engine.register_fn("ui_rows", |_: Array| {});
        register_regex(&mut engine);
        stub_surfaces(&mut engine);

        let db = store.clone();
        engine.register_fn("data_get", move |key: &str| -> Dynamic {
            match db.lock().unwrap().get(key) {
                Some(value) => Dynamic::from(value.clone()),
                None => Dynamic::UNIT,
            }
        });
        let db = store.clone();
        engine.register_fn("data_set", move |key: &str, value: &str| -> bool {
            db.lock().unwrap().insert(key.to_owned(), value.to_owned());
            true
        });
        engine.register_fn("http_get", |_url: &str| -> Map {
            let mut map = Map::new();
            map.insert("ok".into(), Dynamic::from(true));
            map.insert("status".into(), Dynamic::from(200_i64));
            map.insert("body".into(), Dynamic::from(String::from(RULES_FEED)));
            map.insert("error".into(), Dynamic::from(String::new()));
            map
        });
        engine.register_fn("parse_xml", |text: &str| -> Dynamic {
            parse_xml(text).unwrap_or(Dynamic::UNIT)
        });
        engine
    }

    #[test]
    fn the_rss_plugin_auto_downloads_what_its_rules_match() {
        let store: Store = Arc::default();
        let added: Arc<Mutex<Vec<String>>> = Arc::default();

        {
            let mut db = store.lock().unwrap();
            db.insert(
                String::from("feeds"),
                String::from("https://example.invalid/feed.xml"),
            );
            // enabled \t name \t must \t must not \t save path.
            // "ubuntu,debian" is the comma-as-OR form the plugin documents.
            db.insert(
                String::from("rules"),
                String::from("1\tISOs\tubuntu,debian amd64\tbeta\tD:\\isos"),
            );
        }

        let mut engine = feed_engine(&store);

        // The options form, because the rule names a save path - that is what
        // the auto-downloader calls now. The bare form returns false so that a
        // regression to it shows up as nothing being added rather than as a
        // download that quietly lost the rule's save path.
        let sink = added.clone();
        engine.register_fn("add_torrent_url", move |url: &str, opts: Map| -> bool {
            assert_eq!(
                field(&opts, "save_path"),
                "D:\\isos",
                "the rule's save path should reach the host"
            );
            sink.lock().unwrap().push(url.to_owned());
            true
        });
        engine.register_fn("add_torrent_url", |_url: &str| -> bool { false });
        engine.register_fn("add_torrent_url", |_url: &str, _save_path: &str| -> bool {
            false
        });

        let source = include_str!("../../docs/plugins/rss.rhai");
        let ast = engine
            .compile(source)
            .expect("docs/plugins/rss.rhai must compile");
        let mut scope = rhai::Scope::new();
        engine
            .run_ast_with_scope(&mut scope, &ast)
            .expect("the top level should run");
        let _ = engine
            .call_fn::<Dynamic>(&mut scope, &ast, "on_session_start", ())
            .expect("on_session_start should not fail");

        let _ = engine
            .call_fn::<Dynamic>(
                &mut scope,
                &ast,
                "on_ui_menu",
                (String::from("runrules"),),
            )
            .expect("the rules sweep should not fail");

        assert_eq!(
            added.lock().unwrap().clone(),
            vec![String::from("https://example.invalid/wanted.torrent")],
            "the rule should take the plain amd64 item, reject the BETA one on \
             `must not contain`, and reject Fedora on `must contain`"
        );

        // Taken once, and not again on the next sweep.
        let _ = engine
            .call_fn::<Dynamic>(
                &mut scope,
                &ast,
                "on_ui_menu",
                (String::from("runrules"),),
            )
            .expect("the second sweep should not fail");
        assert_eq!(
            added.lock().unwrap().len(),
            1,
            "the same item was downloaded twice"
        );
        assert!(
            store.lock().unwrap()["seen"].contains("wanted.torrent"),
            "the link was not remembered"
        );
    }

    /// A rule can use a regular expression instead of words.
    ///
    /// The point of the `re:` prefix: "amd64 but not the beta" is easy with
    /// words, and "S02 only, any episode" is not.
    #[test]
    fn an_rss_rule_can_match_with_a_regular_expression() {
        let store: Store = Arc::default();
        let added: Arc<Mutex<Vec<String>>> = Arc::default();
        {
            let mut db = store.lock().unwrap();
            db.insert(
                String::from("feeds"),
                String::from("https://example.invalid/feed.xml"),
            );
            // Anchored, so "Ubuntu 24.04 Desktop amd64 BETA" is excluded by the
            // end-of-string anchor rather than by a must-not-contain term.
            db.insert(
                String::from("rules"),
                String::from(r"1	Exact	re:^Ubuntu \d+\.\d+ Desktop amd64$		"),
            );
        }

        let mut engine = feed_engine(&store);
        let sink = added.clone();
        engine.register_fn("add_torrent_url", move |url: &str| -> bool {
            sink.lock().unwrap().push(url.to_owned());
            true
        });
        // The form the auto-downloader uses, so a rule's save path, label and
        // paused flag have somewhere to go. Same sink: what matters to these
        // tests is which links were added, not how they were asked for.
        let sink = added.clone();
        engine.register_fn("add_torrent_url", move |url: &str, _opts: Map| -> bool {
            sink.lock().unwrap().push(url.to_owned());
            true
        });

        let source = include_str!("../../docs/plugins/rss.rhai");
        let ast = engine.compile(source).expect("rss.rhai must compile");
        let mut scope = rhai::Scope::new();
        engine.run_ast_with_scope(&mut scope, &ast).unwrap();
        let _ = engine
            .call_fn::<Dynamic>(&mut scope, &ast, "on_session_start", ())
            .unwrap();
        let _ = engine
            .call_fn::<Dynamic>(&mut scope, &ast, "on_ui_menu", (String::from("runrules"),))
            .unwrap();

        assert_eq!(
            added.lock().unwrap().clone(),
            vec![String::from("https://example.invalid/wanted.torrent")],
            "the anchored pattern should take only the exact title"
        );
    }

    /// A rule that is switched off does nothing, which is the whole point of
    /// being able to switch one off.
    #[test]
    fn a_disabled_rss_rule_downloads_nothing() {
        let store: Store = Arc::default();
        let added: Arc<Mutex<Vec<String>>> = Arc::default();
        {
            let mut db = store.lock().unwrap();
            db.insert(
                String::from("feeds"),
                String::from("https://example.invalid/feed.xml"),
            );
            db.insert(String::from("rules"), String::from("0\tISOs\tubuntu\t\t"));
        }

        let mut engine = feed_engine(&store);
        let sink = added.clone();
        engine.register_fn("add_torrent_url", move |url: &str| -> bool {
            sink.lock().unwrap().push(url.to_owned());
            true
        });
        // The form the auto-downloader uses, so a rule's save path, label and
        // paused flag have somewhere to go. Same sink: what matters to these
        // tests is which links were added, not how they were asked for.
        let sink = added.clone();
        engine.register_fn("add_torrent_url", move |url: &str, _opts: Map| -> bool {
            sink.lock().unwrap().push(url.to_owned());
            true
        });

        let source = include_str!("../../docs/plugins/rss.rhai");
        let ast = engine.compile(source).expect("rss.rhai must compile");
        let mut scope = rhai::Scope::new();
        engine.run_ast_with_scope(&mut scope, &ast).unwrap();
        let _ = engine
            .call_fn::<Dynamic>(&mut scope, &ast, "on_session_start", ())
            .unwrap();
        let _ = engine
            .call_fn::<Dynamic>(&mut scope, &ast, "on_ui_menu", (String::from("runrules"),))
            .unwrap();

        assert!(
            added.lock().unwrap().is_empty(),
            "a disabled rule downloaded something"
        );
    }

    /// An engine that can run rss.rhai's pure helpers - the matching, the
    /// episode arithmetic - without a feed, a store or a window behind it.
    fn rss_engine() -> (rhai::Engine, rhai::AST) {
        let mut engine = rhai::Engine::new();
        crate::plugins::rhai_host::apply_limits(&mut engine);
        register_regex(&mut engine);
        stub_surfaces(&mut engine);
        engine.register_fn("log", |_: &str| {});
        engine.register_fn("notify", |_: &str, _: &str| {});
        engine.register_fn("ui_status", |_: &str| {});
        engine.register_fn("ui_rows", |_: Array| {});
        engine.register_fn("data_get", |_: &str| -> Dynamic { Dynamic::UNIT });
        engine.register_fn("data_set", |_: &str, _: &str| -> bool { true });
        engine.register_fn("http_get", |_: &str| -> Map { Map::new() });
        engine.register_fn("parse_xml", |_: &str| -> Dynamic { Dynamic::UNIT });
        engine.register_fn("add_torrent_url", |_: &str| -> bool { true });
        engine.register_fn("add_torrent_url", |_: &str, _: Map| -> bool { true });
        let ast = engine
            .compile(include_str!("../../docs/plugins/rss.rhai"))
            .expect("rss.rhai must compile");
        (engine, ast)
    }

    /// Season and episode, out of the two forms anybody writes them in.
    #[test]
    fn rss_reads_an_episode_number_from_a_title() {
        let (engine, ast) = rss_engine();
        let mut scope = rhai::Scope::new();
        engine.run_ast_with_scope(&mut scope, &ast).unwrap();

        let mut ep = |title: &str| -> Option<(i64, i64)> {
            let out: Dynamic = engine
                .call_fn(&mut scope, &ast, "episode_of", (String::from(title),))
                .unwrap();
            out.try_cast::<Map>().map(|m| {
                (
                    m.get("season").unwrap().clone().cast::<i64>(),
                    m.get("episode").unwrap().clone().cast::<i64>(),
                )
            })
        };

        assert_eq!(ep("Some.Show.S01E02.1080p"), Some((1, 2)));
        assert_eq!(ep("Some Show s3e14 720p"), Some((3, 14)));
        assert_eq!(ep("Some Show 2x07 HDTV"), Some((2, 7)));
        // A resolution is not an episode: "1080p" must not read as 10x80.
        assert_eq!(ep("Ubuntu 24.04 Desktop amd64"), None);
        assert_eq!(ep("Some Show 1080p"), None);
    }

    /// The episode filter syntax, clause by clause.
    #[test]
    fn rss_episode_filters_read_every_clause_shape() {
        let (engine, ast) = rss_engine();
        let mut scope = rhai::Scope::new();
        engine.run_ast_with_scope(&mut scope, &ast).unwrap();

        let mut hit = |filter: &str, season: i64, episode: i64| -> bool {
            let mut ep = Map::new();
            ep.insert("season".into(), Dynamic::from(season));
            ep.insert("episode".into(), Dynamic::from(episode));
            engine
                .call_fn(&mut scope, &ast, "episode_filter_matches",
                         (String::from(filter), ep))
                .unwrap()
        };

        // "1x25-;" - episode 25 onward, and every later season.
        assert!(!hit("1x25-;", 1, 24));
        assert!(hit("1x25-;", 1, 25));
        assert!(hit("1x25-;", 1, 99));
        assert!(hit("1x25-;", 2, 1), "later seasons are included");

        // A closed range stays inside its season.
        assert!(hit("1x1-10;", 1, 1));
        assert!(hit("1x1-10;", 1, 10));
        assert!(!hit("1x1-10;", 1, 11));
        assert!(!hit("1x1-10;", 2, 5));

        // A whole season.
        assert!(hit("2x;", 2, 1));
        assert!(hit("2x;", 2, 300));
        assert!(!hit("2x;", 3, 1));

        // Several clauses, and single episodes.
        assert!(hit("1x2;1x5;", 1, 2));
        assert!(hit("1x2;1x5;", 1, 5));
        assert!(!hit("1x2;1x5;", 1, 3));

        // A filter that parses to nothing cannot reject anything: a typo must
        // not silently switch a rule off.
        assert!(hit("nonsense", 4, 4));
    }

    /// The word form, the regex form, and the guard against a rule that would
    /// match everything.
    #[test]
    fn rss_rule_matching_follows_the_documented_rules() {
        let (engine, ast) = rss_engine();
        let mut scope = rhai::Scope::new();
        engine.run_ast_with_scope(&mut scope, &ast).unwrap();

        let rule = |must: &str, must_not: &str, regex: bool, episodes: &str| -> Map {
            let mut m = Map::new();
            m.insert("enabled".into(), Dynamic::from(true));
            m.insert("name".into(), Dynamic::from(String::from("r")));
            m.insert("must".into(), Dynamic::from(String::from(must)));
            m.insert("must_not".into(), Dynamic::from(String::from(must_not)));
            m.insert("regex".into(), Dynamic::from(regex));
            m.insert("episodes".into(), Dynamic::from(String::from(episodes)));
            m
        };
        let mut check = |r: Map, title: &str| -> bool {
            engine
                .call_fn(&mut scope, &ast, "rule_matches", (r, String::from(title)))
                .unwrap()
        };

        // Every term must appear, in any order, ignoring case.
        assert!(check(rule("ubuntu desktop", "", false, ""), "Ubuntu 24.04 DESKTOP"));
        assert!(!check(rule("ubuntu desktop", "", false, ""), "Ubuntu 24.04 Server"));

        // Alternatives with "|".
        assert!(check(rule("ubuntu|debian amd64", "", false, ""), "Debian 12 amd64"));
        assert!(!check(rule("ubuntu|debian amd64", "", false, ""), "Fedora 40 amd64"));

        // Must-not rejects on any term.
        assert!(!check(rule("ubuntu", "beta rc", false, ""), "Ubuntu 24.04 beta"));
        assert!(check(rule("ubuntu", "beta rc", false, ""), "Ubuntu 24.04"));

        // Regex mode treats both fields as patterns.
        assert!(check(rule(r"^Show S0\dE\d+", "", true, ""), "Show S02E11 1080p"));
        assert!(!check(rule(r"^Show S0\dE\d+", "", true, ""), "Other S02E11"));

        // A disabled rule matches nothing.
        let mut off = rule("ubuntu", "", false, "");
        off.insert("enabled".into(), Dynamic::from(false));
        assert!(!check(off, "Ubuntu 24.04"));

        // A rule with nothing to match on would take every item in every feed.
        assert!(!check(rule("", "", false, ""), "anything at all"));

        // An episode filter narrows an otherwise matching rule, and an item
        // with no episode in its title is not one of a series' episodes.
        assert!(check(rule("show", "", false, "1x2;"), "Show S01E02 1080p"));
        assert!(!check(rule("show", "", false, "1x2;"), "Show S01E03 1080p"));
        assert!(!check(rule("show", "", false, "1x2;"), "Show 1080p"));
    }

    /// A rule written by the five-field version still loads, and comes back
    /// with the new fields at their defaults. Somebody's rules survive the
    /// upgrade or this was not worth shipping.
    #[test]
    fn rss_reads_rules_written_by_the_older_format() {
        let (engine, ast) = rss_engine();
        let mut scope = rhai::Scope::new();
        engine.run_ast_with_scope(&mut scope, &ast).unwrap();

        let old = "1\tISOs\tubuntu desktop\tbeta\tD:\\isos";
        let parsed: Map = engine
            .call_fn(&mut scope, &ast, "parse_rule", (String::from(old),))
            .unwrap();

        let text = |k: &str| parsed.get(k).unwrap().clone().cast::<String>();
        let flag = |k: &str| parsed.get(k).unwrap().clone().cast::<bool>();
        assert!(flag("enabled"));
        assert_eq!(text("name"), "ISOs");
        assert_eq!(text("must"), "ubuntu desktop");
        assert_eq!(text("must_not"), "beta");
        assert_eq!(text("save_path"), "D:\\isos");
        assert!(!flag("regex"), "regex defaults off");
        assert!(!flag("smart"));
        assert_eq!(text("episodes"), "");
        assert_eq!(parsed.get("ignore_days").unwrap().clone().cast::<i64>(), 0);

        // ...and a rule written now round-trips through the line format.
        let line: String = engine
            .call_fn(&mut scope, &ast, "rule_line", (parsed.clone(),))
            .unwrap();
        let again: Map = engine
            .call_fn(&mut scope, &ast, "parse_rule", (line,))
            .unwrap();
        assert_eq!(
            again.get("save_path").unwrap().clone().cast::<String>(),
            "D:\\isos"
        );
    }

    /// A number typed into a form is not necessarily a number. Rhai's own
    /// `parse_int` throws on one that is not, which would abandon the rest of
    /// the handler - so the plugin checks first.
    #[test]
    fn rss_survives_a_number_field_with_letters_in_it() {
        let (engine, ast) = rss_engine();
        let mut scope = rhai::Scope::new();
        engine.run_ast_with_scope(&mut scope, &ast).unwrap();

        let mut to_int = |text: &str, fallback: i64| -> i64 {
            engine
                .call_fn(&mut scope, &ast, "to_int", (String::from(text), fallback))
                .unwrap()
        };
        assert_eq!(to_int("42", 7), 42);
        assert_eq!(to_int("  9 ", 7), 9);
        assert_eq!(to_int("", 7), 7);
        assert_eq!(to_int("soon", 7), 7);
        assert_eq!(to_int("12 days", 7), 7);
    }

    /// Saving a form is what writes a rule, so this is the path every rule
    /// now takes. Checked through the store rather than by inspecting the
    /// script's own variables: what survives a restart is what was written.
    #[test]
    fn rss_forms_write_settings_and_rules() {
        let store: Store = Arc::default();

        let mut engine = rhai::Engine::new();
        crate::plugins::rhai_host::apply_limits(&mut engine);
        register_regex(&mut engine);
        stub_surfaces(&mut engine);
        engine.register_fn("log", |_: &str| {});
        engine.register_fn("notify", |_: &str, _: &str| {});
        engine.register_fn("ui_status", |_: &str| {});
        engine.register_fn("ui_rows", |_: Array| {});
        engine.register_fn("http_get", |_: &str| -> Map { Map::new() });
        engine.register_fn("parse_xml", |_: &str| -> Dynamic { Dynamic::UNIT });
        engine.register_fn("add_torrent_url", |_: &str| -> bool { true });
        engine.register_fn("add_torrent_url", |_: &str, _: Map| -> bool { true });

        let db = store.clone();
        engine.register_fn("data_get", move |key: &str| -> Dynamic {
            match db.lock().unwrap().get(key) {
                Some(value) => Dynamic::from(value.clone()),
                None => Dynamic::UNIT,
            }
        });
        let db = store.clone();
        engine.register_fn("data_set", move |key: &str, value: &str| -> bool {
            db.lock().unwrap().insert(key.to_owned(), value.to_owned());
            true
        });
        let db = store.clone();
        engine.register_fn("data_remove", move |key: &str| {
            db.lock().unwrap().remove(key);
        });

        let ast = engine
            .compile(include_str!("../../docs/plugins/rss.rhai"))
            .expect("rss.rhai must compile");
        let mut scope = rhai::Scope::new();
        engine.run_ast_with_scope(&mut scope, &ast).unwrap();
        let _: Dynamic = engine
            .call_fn(&mut scope, &ast, "on_session_start", ())
            .unwrap();

        // --- the settings form ---------------------------------------------
        let mut values = Map::new();
        for (k, v) in [
            ("interval", "30"),
            ("articles", "12"),
            ("auto", ""),
            ("repacks", "1"),
        ] {
            values.insert(k.into(), Dynamic::from(String::from(v)));
        }
        let _: Dynamic = engine
            .call_fn(&mut scope, &ast, "on_ui_form", (String::from("settings"), values))
            .expect("saving the settings form should not fail");

        {
            let db = store.lock().unwrap();
            assert_eq!(db.get("set.interval").unwrap(), "30");
            assert_eq!(db.get("set.articles").unwrap(), "12");
            // An unticked box is the empty string, which is how "off" is told
            // apart from "never set" - the latter is absent entirely.
            assert_eq!(db.get("set.auto").unwrap(), "");
            assert_eq!(db.get("set.repacks").unwrap(), "1");
        }

        // --- the rule form -------------------------------------------------
        let mut values = Map::new();
        for (k, v) in [
            ("name", "Shows"),
            ("enabled", "1"),
            ("must", "some show"),
            ("must_not", "cam"),
            ("regex", ""),
            ("episodes", "1x2-;"),
            ("smart", "1"),
            ("ignore_days", "3"),
            ("label", "TV"),
            ("save_path", "D:\\tv"),
            ("paused", ""),
            ("feeds", ""),
        ] {
            values.insert(k.into(), Dynamic::from(String::from(v)));
        }
        let _: Dynamic = engine
            .call_fn(&mut scope, &ast, "on_ui_form", (String::from("rule"), values))
            .expect("saving the rule form should not fail");

        let line = store.lock().unwrap().get("rules").cloned().unwrap_or_default();
        let fields: Vec<&str> = line.split('\t').collect();
        assert_eq!(fields[0], "1", "enabled");
        assert_eq!(fields[1], "Shows");
        assert_eq!(fields[2], "some show");
        assert_eq!(fields[3], "cam");
        assert_eq!(fields[4], "D:\\tv");
        assert_eq!(fields[5], "0", "regex off");
        assert_eq!(fields[6], "1x2-;");
        assert_eq!(fields[7], "1", "smart on");
        assert_eq!(fields[8], "3", "ignore days");
        assert_eq!(fields[9], "TV");
        assert_eq!(fields[10], "0", "not paused");

        // A rule with nothing to match on is refused rather than written: it
        // would take every item in every feed.
        let mut empty = Map::new();
        for k in ["name", "enabled", "must", "must_not", "regex", "episodes",
                  "smart", "ignore_days", "label", "save_path", "paused", "feeds"] {
            empty.insert(k.into(), Dynamic::from(String::new()));
        }
        empty.insert("name".into(), Dynamic::from(String::from("Everything")));
        let _: Dynamic = engine
            .call_fn(&mut scope, &ast, "on_ui_form", (String::from("rule"), empty))
            .expect("a refused form is not an error");
        let after = store.lock().unwrap().get("rules").cloned().unwrap_or_default();
        assert!(
            !after.contains("Everything"),
            "a rule with no criteria was written anyway"
        );
    }

    /// Build an engine with just the regex functions on it.
    fn regex_engine() -> rhai::Engine {
        let mut engine = rhai::Engine::new();
        crate::plugins::rhai_host::apply_limits(&mut engine);
        register_regex(&mut engine);
        engine
    }

    #[test]
    fn regex_match_answers_yes_and_no() {
        let engine = regex_engine();
        assert!(
            engine
                .eval::<bool>(r#"regex_match("^Ubuntu \\d+\\.\\d+", "Ubuntu 24.04 Desktop")"#)
                .unwrap()
        );
        assert!(
            !engine
                .eval::<bool>(r#"regex_match("^Debian", "Ubuntu 24.04 Desktop")"#)
                .unwrap()
        );
    }

    #[test]
    fn regex_find_returns_the_matched_text() {
        let engine = regex_engine();
        assert_eq!(
            engine
                .eval::<String>(r#"regex_find("\\d+\\.\\d+", "Ubuntu 24.04 Desktop")"#)
                .unwrap(),
            "24.04"
        );
        // No match is the empty string, not an error.
        assert_eq!(
            engine
                .eval::<String>(r#"regex_find("\\d{9}", "Ubuntu")"#)
                .unwrap(),
            ""
        );
    }

    /// Groups come back in order with the whole match first, and an optional
    /// group that did not participate holds "" so the positions still line up.
    #[test]
    fn regex_captures_keeps_group_positions() {
        let engine = regex_engine();
        let groups = engine
            .eval::<Array>(r#"regex_captures("(\\d+)x(\\d+)", "Show 2x07 720p")"#)
            .unwrap();
        let groups: Vec<String> = groups
            .into_iter()
            .map(|g| g.into_string().unwrap())
            .collect();
        assert_eq!(groups, vec!["2x07", "2", "07"]);

        let optional = engine
            .eval::<Array>(r#"regex_captures("(a)(b)?", "a")"#)
            .unwrap();
        let optional: Vec<String> = optional
            .into_iter()
            .map(|g| g.into_string().unwrap())
            .collect();
        assert_eq!(optional, vec!["a", "a", ""]);

        // No match at all is an empty array rather than a row of blanks.
        assert!(
            engine
                .eval::<Array>(r#"regex_captures("(z)", "a")"#)
                .unwrap()
                .is_empty()
        );
    }

    /// A pattern that will not compile must not take the plugin down with it.
    #[test]
    fn a_broken_pattern_reports_no_match_rather_than_throwing() {
        let engine = regex_engine();
        assert!(
            !engine
                .eval::<bool>(r#"regex_match("(unclosed", "anything")"#)
                .unwrap()
        );
        assert_eq!(
            engine
                .eval::<String>(r#"regex_find("(unclosed", "anything")"#)
                .unwrap(),
            ""
        );
        assert!(
            engine
                .eval::<Array>(r#"regex_captures("(unclosed", "anything")"#)
                .unwrap()
                .is_empty()
        );
    }

    /// The reason a plugin can be handed an unvetted pattern at all.
    ///
    /// `(a+)+$` against a run of `a` with no trailing `b` is the textbook
    /// catastrophic-backtracking case: a PCRE-style engine takes exponential
    /// time and hangs the thread. This one compiles to an automaton with no
    /// backtracking, so it answers immediately - and the assertion is on the
    /// clock, because "returns false" alone would also be true of an engine
    /// that took a week to do it.
    #[test]
    fn a_pathological_pattern_does_not_hang() {
        let engine = regex_engine();
        let started = std::time::Instant::now();
        let matched = engine
            .eval::<bool>(r#"regex_match("(a+)+$", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa!")"#)
            .unwrap();
        assert!(!matched);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "took {:?}, which means this is not the linear-time engine",
            started.elapsed()
        );
    }

    /// The whole reason `parse_xml` exists: a feed reader has to get the title,
    /// the link and the enclosure URL out of an ordinary RSS document.
    #[test]
    fn an_rss_item_can_be_read_out_of_a_feed() {
        let root = parse_xml(FEED).expect("feed should parse").cast::<Map>();

        let item = find(&root, "item").expect("there is an item");
        // Entities decoded, so a title is what a person would read.
        assert_eq!(text_of(&item, "title"), "Ubuntu 24.04 & friends");
        assert_eq!(text_of(&item, "link"), "https://example.invalid/one.torrent");
        // CDATA kept: this is where feeds put the description.
        assert_eq!(text_of(&item, "description"), "<b>seeded</b> & ready");

        // A self-closing element with the attribute that actually names the
        // torrent - the common case for feeds that do not use <link>.
        let enclosure = find(&item, "enclosure").expect("there is an enclosure");
        let attrs = enclosure.get("attrs").unwrap().clone().cast::<Map>();
        assert_eq!(
            attrs.get("url").unwrap().clone().into_string().unwrap(),
            "https://example.invalid/one.torrent"
        );
    }

    /// Malformed input is a returned unit, not a panic and not a hang: the
    /// document came off the internet.
    #[test]
    fn broken_xml_is_a_unit_rather_than_a_panic() {
        assert!(parse_xml("<a><b></a>").is_none());
        assert!(parse_xml("<a>").is_none(), "unclosed tags are not a document");
        assert!(parse_xml("not xml at all").is_none());
    }

    /// Depth is what the byte ceiling does not bound.
    #[test]
    fn deeply_nested_xml_gives_up_instead_of_blowing_the_stack() {
        let deep = format!("{}{}", "<a>".repeat(XML_DEPTH + 10), "</a>".repeat(XML_DEPTH + 10));
        assert!(parse_xml(&deep).is_none());
    }

    /// The permission is "contact servers", not "read the disk".
    #[test]
    fn only_http_urls_are_fetchable() {
        assert!(checked_url("https://example.invalid/feed.xml").is_ok());
        assert!(checked_url("  http://example.invalid/feed.xml  ").is_ok());
        for bad in ["file:///etc/passwd", "ftp://example.invalid", "/etc/passwd"] {
            assert!(checked_url(bad).is_err(), "{bad} should be refused");
        }
    }

    /// Two plugins with a key in common must not see each other's value.
    #[test]
    fn one_plugins_store_is_not_anothers() {
        let cfg = test_cfg();
        assert!(store_set(&cfg, &store_key("rss"), "seen", "a"));
        assert!(store_set(&cfg, &store_key("other"), "seen", "b"));

        assert_eq!(read_store(&cfg, &store_key("rss")).get("seen").unwrap(), "a");
        assert_eq!(read_store(&cfg, &store_key("other")).get("seen").unwrap(), "b");
    }

    /// A full store refuses the write and says so, rather than accepting it
    /// and quietly dropping the value.
    #[test]
    fn a_full_store_refuses_the_write() {
        let cfg = test_cfg();
        let key = store_key("greedy");
        assert!(store_set(&cfg, &key, "small", "value"));

        assert!(
            !store_set(&cfg, &key, "huge", &"x".repeat(DATA_LIMIT + 1)),
            "a value over the ceiling must be refused"
        );
        // The refused write left the store as it was.
        let store = read_store(&cfg, &key);
        assert_eq!(store.get("small").unwrap(), "value");
        assert!(!store.contains_key("huge"));
    }

    #[test]
    fn json_becomes_something_rhai_can_walk() {
        let map = serde_json::from_str::<Dynamic>(
            r#"{"n": 3, "f": 1.5, "s": "x", "b": true, "a": [1, 2], "z": null}"#,
        )
        .unwrap()
        .cast::<Map>();

        assert_eq!(map.get("n").unwrap().clone().as_int().unwrap(), 3);
        assert_eq!(map.get("f").unwrap().clone().as_float().unwrap(), 1.5);
        assert_eq!(map.get("s").unwrap().clone().into_string().unwrap(), "x");
        assert!(map.get("b").unwrap().clone().as_bool().unwrap());
        assert_eq!(map.get("a").unwrap().clone().cast::<Array>().len(), 2);
        assert!(map.get("z").unwrap().is_unit());
    }

    /// The RSS plugin, end to end, against a canned feed.
    ///
    /// The point is not to test Rhai. It is to prove the subsystems compose
    /// into the thing they were added for: `http_get` feeds `parse_xml`,
    /// `parse_xml` feeds `ui_rows`, `data_*` carries the feed list across
    /// calls, and a click reaches `add_torrent_url` with the URL the feed gave.
    /// Only the session-touching functions are stubs - the XML parser under
    /// test here is the real one.
    #[test]
    fn the_rss_plugin_turns_a_feed_into_clickable_rows() {
        let rows: Arc<Mutex<Vec<String>>> = Arc::default();
        let status: Arc<Mutex<String>> = Arc::default();
        let store: Store = Arc::default();
        let added: Arc<Mutex<Vec<String>>> = Arc::default();

        store
            .lock()
            .unwrap()
            .insert(String::from("feeds"), String::from("https://example.invalid/feed.xml"));

        // The host's limits, not Rhai's defaults: the point is to check the
        // plugin against the engine it will actually run in.
        let mut engine = rhai::Engine::new();
        crate::plugins::rhai_host::apply_limits(&mut engine);
        engine.register_fn("log", |_: &str| {});
        stub_surfaces(&mut engine);

        let sink = status.clone();
        engine.register_fn("ui_status", move |text: &str| {
            *sink.lock().unwrap() = text.to_owned();
        });

        let sink = rows.clone();
        engine.register_fn("ui_rows", move |items: Array| {
            *sink.lock().unwrap() = items
                .into_iter()
                .filter_map(|i| i.try_cast::<Map>())
                .map(|m| format!("{}|{}|{}", field(&m, "title"), field(&m, "id"), field(&m, "subtitle")))
                .collect();
        });

        let db = store.clone();
        engine.register_fn("data_get", move |key: &str| -> Dynamic {
            match db.lock().unwrap().get(key) {
                Some(value) => Dynamic::from(value.clone()),
                None => Dynamic::UNIT,
            }
        });

        let db = store.clone();
        engine.register_fn("data_set", move |key: &str, value: &str| -> bool {
            db.lock().unwrap().insert(key.to_owned(), value.to_owned());
            true
        });

        engine.register_fn("http_get", |_url: &str| -> Map {
            let mut map = Map::new();
            map.insert("ok".into(), Dynamic::from(true));
            map.insert("status".into(), Dynamic::from(200_i64));
            map.insert("body".into(), Dynamic::from(String::from(FEED)));
            map.insert("error".into(), Dynamic::from(String::new()));
            map
        });

        // The real parser, not a stub.
        engine.register_fn("parse_xml", |text: &str| -> Dynamic {
            parse_xml(text).unwrap_or(Dynamic::UNIT)
        });

        let sink = added.clone();
        engine.register_fn("add_torrent_url", move |url: &str| -> bool {
            sink.lock().unwrap().push(url.to_owned());
            true
        });
        // The form the auto-downloader uses, so a rule's save path, label and
        // paused flag have somewhere to go. Same sink: what matters to these
        // tests is which links were added, not how they were asked for.
        let sink = added.clone();
        engine.register_fn("add_torrent_url", move |url: &str, _opts: Map| -> bool {
            sink.lock().unwrap().push(url.to_owned());
            true
        });

        let source = include_str!("../../docs/plugins/rss.rhai");
        let ast = engine
            .compile(source)
            .expect("docs/plugins/rss.rhai must compile");

        let mut scope = rhai::Scope::new();
        engine
            .run_ast_with_scope(&mut scope, &ast)
            .expect("the top level should run");

        let _ = engine
            .call_fn::<Dynamic>(&mut scope, &ast, "on_session_start", ())
            .expect("on_session_start should not fail");
        // Nothing fetched yet: a plugin must not reach the network merely
        // because the application started.
        assert!(rows.lock().unwrap().is_empty());

        let _ = engine
            .call_fn::<Dynamic>(&mut scope, &ast, "on_ui_open", ())
            .expect("on_ui_open should not fail");

        let listed = rows.lock().unwrap().clone();
        assert_eq!(
            listed,
            vec![String::from(
                "Ubuntu 24.04 & friends|https://example.invalid/one.torrent|Mon, 01 Sep 2026 10:00:00 GMT"
            )],
            "the enclosure URL should win over <link>, the title should be unescaped,              and the date should reach the row"
        );

        // Clicking the row adds exactly what the feed pointed at.
        let _ = engine
            .call_fn::<Dynamic>(
                &mut scope,
                &ast,
                "on_ui_row",
                (String::from("https://example.invalid/one.torrent"),),
            )
            .expect("on_ui_row should not fail");
        assert_eq!(
            added.lock().unwrap().clone(),
            vec![String::from("https://example.invalid/one.torrent")]
        );

        // Adding a feed goes through the store, so it survives a restart.
        let _ = engine
            .call_fn::<Dynamic>(
                &mut scope,
                &ast,
                "on_ui_button",
                (String::from("add"), String::from("https://example.invalid/second.xml")),
            )
            .expect("on_ui_button should not fail");
        assert_eq!(
            store.lock().unwrap().get("feeds").unwrap(),
            "https://example.invalid/feed.xml\nhttps://example.invalid/second.xml"
        );
    }

    /// Serve `body` once over HTTP on a loopback port, and hand back the URL.
    ///
    /// A real socket rather than a mock: the point of this test is the parts
    /// that only exist outside the process - reqwest, chunked reads, the
    /// status line - which a stubbed `http_get` cannot exercise.
    fn serve_once(body: String) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
        let port = listener.local_addr().unwrap().port();

        let handle = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            // Read the request line and headers; the body is not our concern.
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 200 OK{sep}Content-Type: application/rss+xml{sep}Content-Length: {len}{sep}Connection: close{sep}{sep}{body}",
                sep = "\r\n",
                len = body.len(),
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });

        (format!("http://127.0.0.1:{port}/feed.xml"), handle)
    }

    /// The shipped RSS plugin against a real HTTP server.
    ///
    /// Everything below the plugin is production code: the registered
    /// `http_get`, reqwest, `parse_xml`, and the real key/value store on a real
    /// (in-memory) settings database. Only the window and the torrent add are
    /// recorders, because neither exists without a UI and a session.
    ///
    /// This is the test that answers "does the RSS plugin actually work".
    #[test]
    fn the_rss_plugin_reads_a_real_feed_over_http() {
        let (url, server) = serve_once(String::from(FEED));

        // The plugin thread is not a runtime thread in production either, so
        // this mirrors how `fetch` is really called.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("a runtime for the fetch");
        let handle = runtime.handle().clone();

        let cfg = Arc::new(test_cfg());
        let rows: Arc<Mutex<Vec<String>>> = Arc::default();
        let status: Arc<Mutex<String>> = Arc::default();
        let added: Arc<Mutex<Vec<String>>> = Arc::default();

        let mut engine = rhai::Engine::new();
        crate::plugins::rhai_host::apply_limits(&mut engine);
        engine.register_fn("log", |message: &str| println!("plugin: {message}"));
        stub_surfaces(&mut engine);

        let sink = status.clone();
        engine.register_fn("ui_status", move |text: &str| {
            *sink.lock().unwrap() = text.to_owned();
        });

        let sink = rows.clone();
        engine.register_fn("ui_rows", move |items: Array| {
            *sink.lock().unwrap() = items
                .into_iter()
                .filter_map(|i| i.try_cast::<Map>())
                .map(|m| format!("{}|{}", field(&m, "title"), field(&m, "id")))
                .collect();
        });

        // The real store, on a real database.
        let (c, key) = (cfg.clone(), store_key("rss"));
        engine.register_fn("data_get", move |k: &str| -> Dynamic {
            match read_store(&c, &key).remove(k) {
                Some(v) => Dynamic::from(v),
                None => Dynamic::UNIT,
            }
        });
        let (c, key) = (cfg.clone(), store_key("rss"));
        engine.register_fn("data_set", move |k: &str, v: &str| -> bool {
            store_set(&c, &key, k, v)
        });

        // The real HTTP path and the real parser.
        let h = handle.clone();
        engine.register_fn("http_get", move |u: &str| -> Map {
            http_get(&h, &reqwest::Client::new(), u)
        });
        engine.register_fn("parse_xml", |text: &str| -> Dynamic {
            parse_xml(text).unwrap_or(Dynamic::UNIT)
        });

        let sink = added.clone();
        engine.register_fn("add_torrent_url", move |u: &str| -> bool {
            sink.lock().unwrap().push(u.to_owned());
            true
        });
        let sink = added.clone();
        engine.register_fn("add_torrent_url", move |u: &str, _opts: Map| -> bool {
            sink.lock().unwrap().push(u.to_owned());
            true
        });

        let ast = engine
            .compile(include_str!("../../docs/plugins/rss.rhai"))
            .expect("rss.rhai must compile");
        let mut scope = rhai::Scope::new();
        engine.run_ast_with_scope(&mut scope, &ast).unwrap();
        let _ = engine
            .call_fn::<Dynamic>(&mut scope, &ast, "on_session_start", ())
            .unwrap();

        // Add the feed the way a person would: type the URL, press the button.
        let _ = engine
            .call_fn::<Dynamic>(
                &mut scope,
                &ast,
                "on_ui_button",
                (String::from("add"), url.clone()),
            )
            .expect("adding a feed should not fail");

        server.join().expect("the server thread should finish");

        // It went over the wire, came back, parsed, and became a row.
        assert_eq!(
            rows.lock().unwrap().clone(),
            vec![String::from(
                "Ubuntu 24.04 & friends|https://example.invalid/one.torrent"
            )],
            "status was: {}",
            status.lock().unwrap()
        );
        // The key and the count, not the sentence: `items_from(1, ...)`.
        assert!(
            status.lock().unwrap().starts_with("items_from(1,"),
            "status was: {}",
            status.lock().unwrap()
        );

        // And the feed was persisted, so a restart would still have it.
        assert_eq!(read_store(&cfg, &store_key("rss")).get("feeds"), Some(&url));

        // Clicking the row reaches the add.
        let _ = engine
            .call_fn::<Dynamic>(
                &mut scope,
                &ast,
                "on_ui_row",
                (String::from("https://example.invalid/one.torrent"),),
            )
            .unwrap();
        assert_eq!(
            added.lock().unwrap().clone(),
            vec![String::from("https://example.invalid/one.torrent")]
        );
    }

    /// A server that is not there is a field to check, not a dead handler.
    #[test]
    fn an_unreachable_server_comes_back_as_an_error_field() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();

        // Port 1 on loopback: nothing listens there, and it fails fast.
        let response = http_get(
            runtime.handle(),
            &reqwest::Client::new(),
            "http://127.0.0.1:1/feed.xml",
        );
        assert!(!response.get("ok").unwrap().clone().as_bool().unwrap());
        assert_eq!(response.get("status").unwrap().clone().as_int().unwrap(), 0);
        assert!(
            !response.get("error").unwrap().clone().into_string().unwrap().is_empty(),
            "an unreachable server should say why"
        );
    }

    /// A feed whose items carry a magnet link in `<link>` rather than an
    /// `<enclosure>` - which is what most torrent feeds actually look like,
    /// and a different branch of the plugin's `item_link` from the one the
    /// enclosure test covers.
    const MAGNET_FEED: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <title>Test feed</title>
    <item>
      <title>Sintel &amp; friends</title>
      <link>magnet:?xt=urn:btih:08ada5a7a6183aae1e09d831df6748d566095a10&amp;dn=Sintel</link>
      <description><![CDATA[A <b>Blender</b> open movie.]]></description>
    </item>
  </channel>
</rss>"#;

    #[test]
    fn a_magnet_in_the_link_element_is_read_and_unescaped() {
        let root = parse_xml(MAGNET_FEED).expect("feed parses").cast::<Map>();
        let item = find(&root, "item").expect("there is an item");

        // The ampersands separating magnet parameters arrive as entities and
        // must come back as ampersands, or the tracker list is lost.
        assert_eq!(
            text_of(&item, "link"),
            "magnet:?xt=urn:btih:08ada5a7a6183aae1e09d831df6748d566095a10&dn=Sintel"
        );
        assert_eq!(text_of(&item, "title"), "Sintel & friends");
    }

    /// The same feed, through the shipped plugin and a real socket: the row's
    /// id must be the magnet, ready to hand straight to `add_torrent_url`.
    #[test]
    fn the_rss_plugin_reads_magnet_links_from_a_real_feed() {
        let (url, server) = serve_once(String::from(MAGNET_FEED));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();

        let cfg = Arc::new(test_cfg());
        let rows: Arc<Mutex<Vec<String>>> = Arc::default();
        let added: Arc<Mutex<Vec<String>>> = Arc::default();

        let mut engine = rhai::Engine::new();
        crate::plugins::rhai_host::apply_limits(&mut engine);
        engine.register_fn("log", |m: &str| println!("plugin: {m}"));
        stub_surfaces(&mut engine);
        engine.register_fn("ui_status", |_: &str| {});

        let sink = rows.clone();
        engine.register_fn("ui_rows", move |items: Array| {
            *sink.lock().unwrap() = items
                .into_iter()
                .filter_map(|i| i.try_cast::<Map>())
                .map(|m| field(&m, "id"))
                .collect();
        });

        let (c, key) = (cfg.clone(), store_key("rss"));
        engine.register_fn("data_get", move |k: &str| -> Dynamic {
            match read_store(&c, &key).remove(k) {
                Some(v) => Dynamic::from(v),
                None => Dynamic::UNIT,
            }
        });
        let (c, key) = (cfg.clone(), store_key("rss"));
        engine.register_fn("data_set", move |k: &str, v: &str| -> bool {
            store_set(&c, &key, k, v)
        });

        let h = runtime.handle().clone();
        engine.register_fn("http_get", move |u: &str| -> Map {
            http_get(&h, &reqwest::Client::new(), u)
        });
        engine.register_fn("parse_xml", |t: &str| -> Dynamic {
            parse_xml(t).unwrap_or(Dynamic::UNIT)
        });

        let sink = added.clone();
        engine.register_fn("add_torrent_url", move |u: &str| -> bool {
            sink.lock().unwrap().push(u.to_owned());
            true
        });
        let sink = added.clone();
        engine.register_fn("add_torrent_url", move |u: &str, _opts: Map| -> bool {
            sink.lock().unwrap().push(u.to_owned());
            true
        });

        let ast = engine
            .compile(include_str!("../../docs/plugins/rss.rhai"))
            .unwrap();
        let mut scope = rhai::Scope::new();
        engine.run_ast_with_scope(&mut scope, &ast).unwrap();
        let _ = engine
            .call_fn::<Dynamic>(&mut scope, &ast, "on_session_start", ())
            .unwrap();
        let _ = engine
            .call_fn::<Dynamic>(&mut scope, &ast, "on_ui_button", (String::from("add"), url))
            .unwrap();
        server.join().unwrap();

        let magnet = "magnet:?xt=urn:btih:08ada5a7a6183aae1e09d831df6748d566095a10&dn=Sintel";
        assert_eq!(rows.lock().unwrap().clone(), vec![String::from(magnet)]);

        let _ = engine
            .call_fn::<Dynamic>(&mut scope, &ast, "on_ui_row", (String::from(magnet),))
            .unwrap();
        assert_eq!(added.lock().unwrap().clone(), vec![String::from(magnet)]);
    }

    /// A plugin gets one dropdown, and it cannot be made arbitrarily tall.
    ///
    /// The count is the abuse worth bounding: the menu bar is shared with the
    /// application's own menus, and a plugin that could fill the screen from
    /// it would be covering the client rather than extending it.
    #[test]
    fn a_menu_is_capped_and_malformed_entries_are_dropped() {
        let entry = |id: &str, label: &str| {
            let mut m = Map::new();
            m.insert("id".into(), Dynamic::from(String::from(id)));
            m.insert("label".into(), Dynamic::from(String::from(label)));
            Dynamic::from_map(m)
        };

        let plenty: Array = (0..MENU_ITEMS_MAX + 25)
            .map(|i| entry(&format!("id{i}"), &format!("Item {i}")))
            .collect();
        let kept = menu_items("greedy", plenty);
        assert_eq!(kept.len(), MENU_ITEMS_MAX);
        // The head is kept, so a plugin's first and most important items are
        // the ones that survive.
        assert_eq!(kept[0], (String::from("id0"), String::from("Item 0")));

        // Anything that is not a map is not an item. A row with no label is
        // still an item - a blank one is the plugin's mistake to see.
        let mixed: Array = vec![
            entry("a", "A"),
            Dynamic::from(42_i64),
            Dynamic::from(String::from("nope")),
            entry("b", "B"),
        ];
        assert_eq!(
            menu_items("mixed", mixed),
            vec![
                (String::from("a"), String::from("A")),
                (String::from("b"), String::from("B")),
            ]
        );
    }

    /// The two ceilings that have to agree.
    ///
    /// `http_get` returns the response body as a Rhai string, so an engine that
    /// cannot hold `HTTP_LIMIT` bytes turns every larger fetch into "Length of
    /// string too large" - an error the plugin author cannot act on, did not
    /// cause, and cannot see coming. They were 4 MB and 64 KB apart, which made
    /// every feed over 64 KB fail.
    #[test]
    fn the_string_ceiling_can_hold_a_whole_response() {
        let mut engine = rhai::Engine::new();
        crate::plugins::rhai_host::apply_limits(&mut engine);
        assert!(
            engine.max_string_size() >= HTTP_LIMIT,
            "a {HTTP_LIMIT} byte fetch cannot fit in a {} byte string",
            engine.max_string_size()
        );
    }

    /// A feed bigger than the old string ceiling, end to end through the
    /// shipped plugin.
    ///
    /// The earlier live test served 43 KB and passed by luck: it was under the
    /// 64 KB limit by twenty kilobytes. This one is deliberately over it, so
    /// the ceilings drifting apart again fails here rather than on a real feed.
    #[test]
    fn a_feed_larger_than_the_old_string_ceiling_still_loads() {
        // ~200 KB: comfortably past 64 KB, and a realistic size for a busy
        // tracker's feed.
        let mut body = String::from(
            "<?xml version=\"1.0\"?>\n<rss version=\"2.0\">\n<channel>\n<title>Big</title>\n",
        );
        let wanted = 200 * 1024;
        let mut n = 0;
        while body.len() < wanted {
            body.push_str(&format!(
                "<item><title>Episode {n} of something with a reasonably long name</title>\
                 <link>magnet:?xt=urn:btih:{n:040x}&amp;dn=Episode+{n}</link>\
                 <description><![CDATA[Filler text to make this item a realistic size.]]></description>\
                 </item>\n"
            ));
            n += 1;
        }
        body.push_str("</channel>\n</rss>\n");
        assert!(body.len() > 64 * 1024, "the feed must exceed the old ceiling");

        let size = body.len();
        // `serve_once` consumes the body and answers exactly one request, and
        // the second half of this test needs a second server.
        let body_again = body.clone();
        let (url, server) = serve_once(body);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();

        let cfg = Arc::new(test_cfg());
        // This test is about the string ceiling, not about the plugin's own
        // "keep N articles per feed" setting - so that is turned off here, or
        // the list would stop at the default of 50 and prove nothing about
        // size. The cap gets its own check at the end.
        store_set(&cfg, &store_key("rss"), "set.articles", "0");
        let rows: Arc<Mutex<Vec<String>>> = Arc::default();
        let status: Arc<Mutex<String>> = Arc::default();

        let mut engine = rhai::Engine::new();
        crate::plugins::rhai_host::apply_limits(&mut engine);
        stub_surfaces(&mut engine);
        engine.register_fn("log", |m: &str| println!("plugin: {m}"));
        engine.register_fn("add_torrent_url", |_: &str| -> bool { true });
        engine.register_fn("add_torrent_url", |_: &str, _opts: Map| -> bool { true });

        let sink = status.clone();
        engine.register_fn("ui_status", move |text: &str| {
            *sink.lock().unwrap() = text.to_owned();
        });
        let sink = rows.clone();
        engine.register_fn("ui_rows", move |items: Array| {
            *sink.lock().unwrap() = items
                .into_iter()
                .filter_map(|i| i.try_cast::<Map>())
                .map(|m| field(&m, "id"))
                .collect();
        });

        let (c, key) = (cfg.clone(), store_key("rss"));
        engine.register_fn("data_get", move |k: &str| -> Dynamic {
            match read_store(&c, &key).remove(k) {
                Some(v) => Dynamic::from(v),
                None => Dynamic::UNIT,
            }
        });
        let (c, key) = (cfg.clone(), store_key("rss"));
        engine.register_fn("data_set", move |k: &str, v: &str| -> bool {
            store_set(&c, &key, k, v)
        });

        let h = runtime.handle().clone();
        engine.register_fn("http_get", move |u: &str| -> Map {
            http_get(&h, &reqwest::Client::new(), u)
        });
        engine.register_fn("parse_xml", |t: &str| -> Dynamic {
            parse_xml(t).unwrap_or(Dynamic::UNIT)
        });

        let ast = engine
            .compile(include_str!("../../docs/plugins/rss.rhai"))
            .unwrap();
        let mut scope = rhai::Scope::new();
        engine.run_ast_with_scope(&mut scope, &ast).unwrap();
        let _ = engine
            .call_fn::<Dynamic>(&mut scope, &ast, "on_session_start", ())
            .unwrap();

        // Adding the feed is what fetches it - the path the screenshot died on.
        let outcome =
            engine.call_fn::<Dynamic>(&mut scope, &ast, "on_ui_button", (String::from("add"), url));
        server.join().unwrap();
        assert!(
            outcome.is_ok(),
            "a {size} byte feed should load, not fail: {:?}",
            outcome.err()
        );

        let listed = rows.lock().unwrap().clone();
        assert_eq!(listed.len(), n, "every item should reach the list");
        assert!(
            listed[0].starts_with("magnet:?xt=urn:btih:"),
            "rows carry the magnet, got {:?}",
            listed.first()
        );

        // ...and the limit does cap it when one is asked for. `read_feed`
        // directly, because that is the function the limit lives in.
        let (url2, server2) = serve_once(body_again);
        let capped = engine
            .call_fn::<rhai::Array>(&mut scope, &ast, "read_feed", (url2, true, 50_i64))
            .expect("reading with a limit should not fail");
        server2.join().unwrap();
        assert_eq!(capped.len(), 50, "the per-feed limit should cap the list");
        // The key, not the sentence. The count in it is the UNCAPPED read
        // above - `read_feed` does not touch the status line - so this asserts
        // the status was drawn at all, which is what it is here for.
        assert!(
            status.lock().unwrap().starts_with("items_from("),
            "status was: {}",
            status.lock().unwrap()
        );
    }

    // ---- against a real session ----------------------------------------------

    use crate::bittorrent::session::live_tests::{Live, folder, make};
    use crate::bittorrent::torrent_create::TorrentVersion;

    /// Every host function a grant of `perms` builds, by name.
    fn granted(session: &Arc<Session>, cfg: &Arc<Configuration>, perms: &[Permission]) -> Vec<HostFn> {
        let grant = Grant {
            name: String::from("api-test"),
            perms: perms.iter().copied().collect(),
            strings: super::super::strings::Strings::load(std::path::Path::new("api-test.lua"), cfg.clone()),
            tick: Rc::new(Cell::new(None)),
        };
        host_functions(session, cfg, &grant)
    }

    /// Call one of `fns` the way a script would.
    fn call(fns: &[HostFn], name: &str, args: Value) -> Result<Value, String> {
        let f = fns.iter().find(|f| f.name == name).unwrap_or_else(|| panic!("no host function {name}"));
        (f.call)(args.as_array().unwrap())
    }

    /// The permission table in docs/PLUGINS.md is the contract a plugin
    /// author and the person approving a plugin both read. Each permission on
    /// its own unlocks exactly the functions its row lists, the two pairs
    /// unlock exactly what the `network` row says they do, and what needs no
    /// permission is what the docs say needs none.
    ///
    /// And a proxy setting that cannot be used leaves a plugin with no
    /// network functions at all, rather than a client that goes direct - a
    /// broken proxy must never become a silent way around it.
    #[test]
    fn each_permission_unlocks_exactly_what_the_docs_say() {
        let live = Live::start("api-permission-table");
        let session = live.session.clone().unwrap();
        let cfg = Arc::new(Configuration::new(live.db.clone()));
        let names = |perms: &[Permission]| -> BTreeSet<&'static str> {
            granted(&session, &cfg, perms).into_iter().map(|f| f.name).collect()
        };
        let docs = include_str!("../../docs/PLUGINS.md");
        let documented = |tag: &str| -> BTreeSet<&str> {
            let row = docs
                .lines()
                .find(|l| l.starts_with(&format!("| `{tag}` |")))
                .unwrap_or_else(|| panic!("docs/PLUGINS.md has no row for {tag}"));
            // The functions, before any `;` or `—` that starts the prose.
            let grants = row.splitn(3, '|').nth(2).unwrap().split([';', '\u{2014}']).next().unwrap();
            grants.split('`').skip(1).step_by(2).collect()
        };

        let free = names(&[]);
        for name in ["log", "t", "now", "os", "tick_every", "ui_icon", "parse_json", "parse_xml", "regex_match"] {
            assert!(free.contains(name), "{name} should need no permission");
        }
        for p in Permission::ALL {
            let unlocked: BTreeSet<&str> = names(&[p]).difference(&free).copied().collect();
            assert_eq!(unlocked, documented(p.tag()), "what `{}` unlocks", p.tag());
        }
        let both = |a: Permission, b: Permission| -> BTreeSet<&str> {
            let (one, other) = (names(&[a]), names(&[b]));
            names(&[a, b]).into_iter().filter(|n| !one.contains(n) && !other.contains(n)).collect()
        };
        assert_eq!(both(Permission::Network, Permission::Add), BTreeSet::from(["add_torrent_url"]));
        assert_eq!(
            both(Permission::Control, Permission::Network),
            BTreeSet::from(["add_tracker", "edit_tracker", "remove_tracker"])
        );

        cfg.set("libtorrent.proxy_type", &2_i64);
        cfg.set("libtorrent.proxy_host", &"not a host name");
        cfg.set("libtorrent.proxy_port", &9_i64);
        let offline = names(&[Permission::Network, Permission::Add]);
        for name in ["http_get", "resolve_magnet", "add_torrent_url"] {
            assert!(!offline.contains(name), "{name} exists with an unusable proxy");
        }
        assert!(offline.contains("add_magnet"), "only the network goes");
    }

    /// The host functions read their arguments as a script writes them, and
    /// refuse what they cannot use with the function and argument named:
    /// nothing for a limit clears it, a fraction of a minute is rounded, a
    /// whole number may arrive as a float, an impossible index or tier does
    /// nothing, `log` refuses what is not text whatever the log level is, and
    /// the desktop is reached through `open` and `notify`
    /// (recorded, under test, rather than shown).
    #[test]
    fn host_functions_take_arguments_as_scripts_write_them() {
        let live = Live::start("api-arguments");
        let hash = live.seed(&folder(&live.data().join("set")), TorrentVersion::V1);
        let session = live.session.clone().unwrap();
        let cfg = Arc::new(Configuration::new(live.db.clone()));
        let fns = granted(&session, &cfg, &Permission::ALL);
        let call = |name: &str, args: Value| call(&fns, name, args);

        call("set_share_limits", json!([hash, 2.5, 90.6])).unwrap();
        assert_eq!(call("share_limits", json!([hash])), Ok(json!({ "ratio": 2.5, "seed_minutes": 91 })));
        call("set_share_limits", json!([hash, null, null])).unwrap();
        assert_eq!(call("share_limits", json!([hash])), Ok(json!({ "ratio": null, "seed_minutes": null })));
        assert_eq!(
            call("set_share_limits", json!([hash, "2", null])),
            Err(String::from("set_share_limits: argument 2 must be a number or nothing"))
        );
        assert_eq!(
            call("set_share_limits", json!([hash, null, "ten"])),
            Err(String::from("set_share_limits: argument 3 must be a whole number or nothing"))
        );

        let priority = || call("files", json!([hash])).unwrap()[0]["priority"].clone();
        call("set_file_priority", json!([hash, 0.0, 0])).unwrap();
        assert_eq!(priority(), json!(0), "a whole float is a whole number");
        call("set_file_priority", json!([hash, -1, 2])).unwrap();
        assert_eq!(priority(), json!(0), "no file -1 to change");
        assert_eq!(
            call("set_file_priority", json!([hash, 0.5, 2])),
            Err(String::from("set_file_priority: argument 2 must be a whole number"))
        );
        assert_eq!(call("add_tracker", json!([hash, "http://127.0.0.1:9/a", -1])), Ok(json!(false)));
        assert!(call("create_label", json!(["  "])).unwrap_err().contains("needs a name"));
        assert_eq!(
            call("search_engine", json!(["Mine", "movies"])),
            Err(String::from("search_engine: argument 2 must be a list"))
        );
        // Refused whatever the log level: no subscriber is listening here.
        assert_eq!(call("log", json!([{ "a": 1 }])), Err(String::from("log: argument 1 must be text")));
        call("data_set", json!(["flag", true])).unwrap();
        assert_eq!(call("data_get", json!(["flag"])), Ok(json!("true")), "stored as the text it reads as");
        assert_eq!(call("magnet_uri", json!(["0000000000000000000000000000000000000000"])), Ok(json!("")));
        assert_eq!(call("stream_url", json!([hash, -1])), Ok(json!("")));

        call("open", json!(["https://example.invalid/opened-by-a-plugin"])).unwrap();
        assert!(crate::core::utils::OPENED.lock().unwrap().iter().any(|t| t == "https://example.invalid/opened-by-a-plugin"));
        call("notify", json!(["From a plugin", "api-arguments"])).unwrap();
        assert!(crate::core::toast::SHOWN.lock().unwrap().iter().any(|(t, b)| t == "From a plugin" && b == "api-arguments"));

        // A magnet nobody can be asked about - no DHT, no tracker, no peer
        // named - is answered at once, not after the timeout.
        let started = std::time::Instant::now();
        let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
        assert_eq!(call("resolve_magnet", json!([magnet])), Ok(Value::Null));
        assert_eq!(call("resolve_magnet", json!(["https://example.invalid/x.torrent"])), Ok(Value::Null));
        assert!(started.elapsed() < Duration::from_secs(10), "took {:?}", started.elapsed());
    }

    /// `http_request` sends the method, headers and body it was given, and
    /// hands back the answer's headers - a repeated one on separate lines.
    /// A request the script got wrong is an error naming what; one the
    /// network refuses is `ok: false`, as `http_get` answers.
    #[test]
    fn http_request_sends_what_it_was_given() {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut echo = String::new();
                let _ = reader.read_line(&mut echo);
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                        break;
                    }
                    let lower = header.to_ascii_lowercase();
                    if let Some(n) = lower.strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap_or(0);
                    }
                    if lower.starts_with("authorization:") || lower.starts_with("user-agent:") {
                        echo.push_str(&lower);
                    }
                }
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);
                echo.push_str(&String::from_utf8_lossy(&body));
                let head = format!(
                    "HTTP/1.1 201 X\r\nSet-Cookie: a=1\r\nSet-Cookie: b=2\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    echo.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(echo.as_bytes());
            }
        });
        let rt = tokio::runtime::Runtime::new().unwrap();
        let client = reqwest::Client::new();
        let request = |v: Value| http_request_value(rt.handle(), &client, &v);

        let got = request(json!({
            "url": format!("{base}/login"),
            "method": "post",
            "headers": { "Authorization": "Bearer t0ken", "User-Agent": "NanoTorrent" },
            "body": "user=me",
        }))
        .unwrap();
        assert_eq!((&got["ok"], &got["status"]), (&json!(true), &json!(201)), "{got}");
        assert_eq!(
            got["body"],
            json!("POST /login HTTP/1.1\r\nauthorization: bearer t0ken\r\nuser-agent: nanotorrent\r\nuser=me")
        );
        assert_eq!(got["headers"]["set-cookie"], json!("a=1\nb=2"));

        // A plain GET by default, with no headers and no body.
        let got = request(json!({ "url": format!("{base}/plain"), "headers": {} })).unwrap();
        assert_eq!(got["body"], json!("GET /plain HTTP/1.1\r\n"));

        for (wrong, says) in [
            (json!("https://example.invalid/"), "must be a map"),
            (json!({ "method": "GET" }), "url is missing"),
            (json!({ "url": base, "method": "TRACE" }), "\"TRACE\" is not"),
            (json!({ "url": base, "headers": { "Bad Name": "x" } }), "not a header name"),
            (json!({ "url": base, "headers": { "X-Split": "a\r\nInjected: 1" } }), "cannot carry"),
            (json!({ "url": base, "headers": ["X-A"] }), "map of name = value"),
        ] {
            let err = request(wrong.clone()).unwrap_err();
            assert!(err.starts_with("http_request: ") && err.contains(says), "{wrong} -> {err}");
        }
        let refused = request(json!({ "url": "file:///etc/passwd" })).unwrap();
        assert_eq!((&refused["ok"], &refused["status"]), (&json!(false), &json!(0)));
        assert!(refused["error"].as_str().unwrap().contains("http"), "{refused}");
    }

    /// What a plugin fetches is bounded and its failures are answers, not
    /// errors: a response past the limit is cut off and reported, a link
    /// that is missing, unreachable or not http adds nothing, and an add's
    /// options are read the way a form sends them - a label that does not
    /// exist is skipped rather than created, and "0" means not paused.
    #[test]
    fn plugin_fetches_are_bounded_and_failures_add_nothing() {
        let live = Live::start("api-fetches");
        let session = live.session.clone().unwrap();
        let cfg = Arc::new(Configuration::new(live.db.clone()));
        // The isolated session's proxy is the discard port; these go to the
        // loopback server instead.
        cfg.set("libtorrent.proxy_type", &0_i64);
        cfg.upsert_label(&crate::core::configuration::Label { id: -1, name: "Films".into(), ..Default::default() });
        let one = make(&folder(&live.root.join("src-1").join("one")), TorrentVersion::V1);
        let two = make(&folder(&live.root.join("src-2").join("two")), TorrentVersion::V1);
        let base = super::super::every_function_tests::serve(vec![
            ("/one.torrent", one),
            ("/two.torrent", two),
            ("/huge", vec![b'x'; HTTP_LIMIT + 1]),
        ]);
        let fns = granted(&session, &cfg, &[Permission::Network, Permission::Add]);
        let call = |name: &str, args: Value| call(&fns, name, args);

        let huge = call("http_get", json!([format!("{base}/huge")])).unwrap();
        assert_eq!((&huge["ok"], &huge["status"], &huge["body"]), (&json!(false), &json!(0), &json!("")));
        assert!(huge["error"].as_str().unwrap().contains("larger than"), "{huge}");

        for dead in [format!("{base}/missing.torrent"), String::from("http://127.0.0.1:1/x.torrent"), String::from("file:///etc/passwd")] {
            assert_eq!(call("add_torrent_url", json!([dead])), Ok(json!(false)), "{dead}");
        }
        assert_eq!(
            call("add_torrent_url", json!([format!("{base}/one.torrent"), 5])),
            Err(String::from("add_torrent_url: argument 2 must be a folder or a map of options"))
        );
        assert!(session.torrents(&Default::default()).is_empty(), "a failed fetch added something");

        let options = json!({ "label": "No such label", "paused": "0" });
        assert_eq!(call("add_torrent_url", json!([format!("{base}/one.torrent"), options])), Ok(json!(true)));
        let options = json!({ "label": "Films", "paused": "yes" });
        assert_eq!(call("add_torrent_url", json!([format!("{base}/two.torrent"), options])), Ok(json!(true)));
        assert_eq!(call("add_torrent_url", json!(["magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=m"])), Ok(json!(true)));
        let folder_only = live.data().join("elsewhere").to_string_lossy().into_owned();
        let magnet = "magnet:?xt=urn:btih:89abcdef0123456789abcdef0123456789abcdef&dn=n";
        assert_eq!(call("add_torrent_url", json!([magnet, folder_only])), Ok(json!(true)), "a folder alone");
        // Listed as soon as the engine has it; the options land just after.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let wanted = |name: &str, paused: bool, label: &str| {
            session.torrents(&session.label_names()).iter().any(|t| t.name == name && t.paused == paused && t.label_name == label)
        };
        while !(wanted("two", true, "Films") && wanted("one", false, "") && session.torrents(&Default::default()).len() == 4) {
            assert!(std::time::Instant::now() < deadline, "the adds did not arrive as asked: {:?}",
                session.torrents(&session.label_names()).iter().map(|t| (t.name.clone(), t.paused, t.label_name.clone())).collect::<Vec<_>>());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The text helpers a feed reader leans on: an entity that cannot be
    /// resolved is kept as written rather than dropped, a document that is
    /// one empty element is still a document, a line of plugin text is cut
    /// with an ellipsis, a menu keeps its first `MENU_ITEMS_MAX` items, and a
    /// plugin making up patterns forever does not grow the regex cache
    /// without bound - nor break matching when it is emptied.
    #[test]
    fn text_helpers_keep_what_they_cannot_use() {
        let doc = xml_value("<r>&#65;&#x42;&bogus;&#xD800;&amp;</r>").unwrap();
        assert_eq!(doc["text"], "AB&bogus;&#xD800;&");
        assert_eq!(xml_value("<only/>").unwrap()["tag"], "only");

        let long = short_text(&"x".repeat(SHORT_TEXT_MAX + 10));
        assert_eq!(long.chars().count(), SHORT_TEXT_MAX);
        assert!(long.ends_with('\u{2026}'));
        assert_eq!(short_text(" two\nlines "), "two lines");

        let items: Vec<Value> = (0..MENU_ITEMS_MAX + 5).map(|i| json!({ "id": i.to_string(), "label": "x" })).collect();
        let kept = menu_values("api-test", &items);
        assert_eq!(kept.len(), MENU_ITEMS_MAX);
        assert_eq!(kept.last().unwrap().0, (MENU_ITEMS_MAX - 1).to_string(), "the first ones are kept");

        let fns = regex_functions();
        let matches = |pattern: &str, text: &str| call(&fns, "regex_match", json!([pattern, text]));
        for i in 0..100 {
            assert_eq!(matches(&format!("^a{{{i}}}$"), &"a".repeat(i)), Ok(json!(true)), "pattern {i}");
        }
        assert_eq!(matches("^a{3}$", "aa"), Ok(json!(false)));
    }
}
