//! Reading and writing preferences from the command line.
//!
//! The Preferences dialog is the only other way to reach most of these, which
//! leaves a headless build (`--no-default-features`) with settings it can read
//! but never change, and a remote box with no way to turn a rate limit down
//! without an X session.
//!
//! Handled before the single-instance IPC check in `main`, for the reason
//! given in [`crate::webui::cli`]: argv is otherwise forwarded to the running
//! window as though it were a torrent to open.
//!
//! The names here are the CLI's own, not the database keys. Half the stored
//! keys still carry PicoTorrent's `libtorrent.` prefix - this build runs
//! librqbit - and none of that is worth exposing to someone writing a script.


use anyhow::{Context, Result};

use crate::core::configuration::Configuration;
use crate::core::environment::Environment;
use crate::ui::translator::Translator;

/// What a setting accepts, and how it is stored.
pub enum Kind {
    /// `true` or `false`.
    Bool,
    /// A whole number in an inclusive range. `unit` is for the listing only.
    Int {
        lo: i64,
        hi: i64,
        unit: &'static str,
    },
    /// Free text. An empty value clears it.
    Text,
    /// Free text that is never read back - see [`SECRET_SET`].
    ///
    /// For a value the program has to keep in the clear because it replays it
    /// to somebody else (a SOCKS password), and which therefore cannot be
    /// hashed. Writing works exactly as `Text` does; reading reports only
    /// whether there is one.
    Secret,
    /// A colour as `#rrggbb`, or empty for the built-in one.
    Color,
    /// A filesystem path that has to exist as a directory.
    Dir,
    /// A filesystem path that has to exist as a file. The sibling of `Dir`,
    /// for the TLS certificate and key: a typo in either would otherwise only
    /// show up as the interface not coming back after a restart.
    File,
    /// One of a fixed set, stored as the string itself.
    Choice(&'static [&'static str]),
    /// One of a fixed set, stored as its **index** - which is how the original
    /// wrote `proxy_type`, and what the session still reads.
    Index(&'static [&'static str]),
    /// One of a fixed set, in `persistent_object` rather than `setting`.
    Persist(&'static [&'static str]),
    /// A locale, checked against the ones this build embeds.
    Locale,
    /// Held in the `listen_interface` table rather than in `setting`.
    ListenAddress,
    ListenPort,
    /// Text that must not be blank: the web interface's address and user name.
    /// An address other than loopback is set with a note that it is exposed.
    Required,
}

pub struct Setting {
    pub name: &'static str,
    /// The `setting` table key. Empty for the kinds that live elsewhere.
    pub key: &'static str,
    /// Locale KEY of the Preferences group this belongs to - not the English
    /// name, so the web drawer's headings translate with everything else. The
    /// CLI ignores it; a flat list of 51 controls would be unusable in a panel.
    pub section: &'static str,
    pub kind: Kind,
}

pub(crate) const THEMES: &[&str] = &["system", "light", "dark"];
pub(crate) const CLOSE_ACTIONS: &[&str] = &["ask", "minimize", "exit"];
/// How the window is drawn - see `ui.renderer`.
pub(crate) const RENDERERS: &[&str] = &["cpu", "gpu"];

/// How a start at login shows itself - see `ui.startup_window`.
pub(crate) const STARTUP_WINDOWS: &[&str] = &["normal", "minimized", "tray"];
pub(crate) const TLS_MODES: &[&str] = &["self-signed", "custom", "off"];
/// What happens to a torrent that has met its share limit. Pause is first
/// because it is the default, and the only one that destroys nothing.
pub(crate) const SHARE_ACTIONS: &[&str] = &["pause", "remove", "remove_with_data"];
/// Index order is the stored value - see `core::http::proxy_url`. Reordering
/// this would silently repoint every existing configuration at another
/// protocol.
const PROXY_TYPES: &[&str] = &[
    "none",
    "socks4",
    "socks5",
    "socks5-password",
    "http",
    "http-password",
];

/// What a secret reads back as when one is set.
///
/// Deliberately not a row of asterisks: a mask that looks like a value invites
/// a client to send it back, and this one is refused on the way in precisely
/// so that a round-trip cannot overwrite the real password with the mask.
/// `(unset)` beside it is the convention the rest of this file already uses.
pub const SECRET_SET: &str = "(set)";

/// Every preference reachable from the command line.
///
/// Deliberately a whitelist rather than a passthrough to the settings table:
/// two thirds of the keys in there are inherited PicoTorrent leftovers that
/// nothing reads, and a generic setter would accept a typo, report success and
/// change nothing.
pub const SETTINGS: &[Setting] = &[
    // --- General ---------------------------------------------------------
    Setting { name: "language", key: "locale_name", section: "general", kind: Kind::Locale },
    Setting { name: "theme", key: "theme_id", section: "general", kind: Kind::Choice(THEMES) },
    Setting { name: "close-action", key: "ui.close_action", section: "general", kind: Kind::Persist(CLOSE_ACTIONS) },
    Setting { name: "show-padding-files", key: "ui.show_padding_files", section: "general", kind: Kind::Bool },
    Setting { name: "skip-add-dialog", key: "skip_add_torrent_dialog", section: "general", kind: Kind::Bool },
    Setting { name: "confirm-remove", key: "ui.confirm_remove_torrent", section: "general", kind: Kind::Bool },
    Setting { name: "confirm-tracker-change", key: "ui.confirm_tracker_change", section: "general", kind: Kind::Bool },
    Setting { name: "tray-icon", key: "show_in_notification_area", section: "general", kind: Kind::Bool },
    Setting { name: "minimize-to-tray", key: "minimize_to_notification_area", section: "general", kind: Kind::Bool },
    Setting { name: "speed-in-title", key: "ui.speed_in_title", section: "general", kind: Kind::Bool },
    Setting { name: "state-colors", key: "ui.state_colors", section: "general", kind: Kind::Bool },
    Setting { name: "color-downloading", key: "ui.state_color.downloading", section: "general", kind: Kind::Color },
    Setting { name: "color-seeding", key: "ui.state_color.seeding", section: "general", kind: Kind::Color },
    Setting { name: "color-completed", key: "ui.state_color.completed", section: "general", kind: Kind::Color },
    Setting { name: "color-stopped", key: "ui.state_color.stopped", section: "general", kind: Kind::Color },
    Setting { name: "color-checking", key: "ui.state_color.checking", section: "general", kind: Kind::Color },
    Setting { name: "color-error", key: "ui.state_color.error", section: "general", kind: Kind::Color },
    Setting { name: "color-progress", key: "ui.state_color.progress", section: "general", kind: Kind::Color },
    Setting { name: "color-selection", key: "ui.state_color.selection", section: "general", kind: Kind::Color },
    Setting { name: "selected-text-outline", key: "ui.selected_text_outline", section: "general", kind: Kind::Bool },
    Setting { name: "selected-text-shadow", key: "ui.selected_text_shadow", section: "general", kind: Kind::Bool },
    Setting { name: "start-with-system", key: "ui.autostart", section: "general", kind: Kind::Bool },
    Setting { name: "startup-window", key: "ui.startup_window", section: "general", kind: Kind::Choice(STARTUP_WINDOWS) },
    Setting { name: "renderer", key: "ui.renderer", section: "general", kind: Kind::Choice(RENDERERS) },
    Setting { name: "notify-complete", key: crate::core::toast::ENABLED_KEY, section: "general", kind: Kind::Bool },
    Setting { name: "check-updates", key: "update_checks.enabled", section: "general", kind: Kind::Bool },
    // No `update-url`: see `updatechecker::RELEASES_URL` for why the endpoint
    // is a constant rather than a setting.

    // --- Downloads -------------------------------------------------------
    Setting { name: "save-path", key: "default_save_path", section: "downloads", kind: Kind::Dir },
    Setting { name: "pause-on-low-disk", key: "pause_on_low_disk_space", section: "downloads", kind: Kind::Bool },
    Setting { name: "low-disk-limit", key: "pause_on_low_disk_space_limit", section: "downloads", kind: Kind::Int { lo: 0, hi: 100, unit: "%" } },
    Setting { name: "active-limit", key: "libtorrent.active_limit", section: "downloads", kind: Kind::Int { lo: 0, hi: 100_000, unit: "torrents" } },
    Setting { name: "active-downloads", key: "libtorrent.active_downloads", section: "downloads", kind: Kind::Int { lo: 0, hi: 100_000, unit: "torrents" } },
    Setting { name: "active-seeds", key: "libtorrent.active_seeds", section: "downloads", kind: Kind::Int { lo: 0, hi: 100_000, unit: "torrents" } },
    Setting { name: "limit-download", key: "libtorrent.enable_download_rate_limit", section: "downloads", kind: Kind::Bool },
    Setting { name: "download-rate-limit", key: "libtorrent.download_rate_limit", section: "downloads", kind: Kind::Int { lo: 0, hi: 10_000_000, unit: "KB/s" } },
    Setting { name: "limit-upload", key: "libtorrent.enable_upload_rate_limit", section: "downloads", kind: Kind::Bool },
    Setting { name: "upload-rate-limit", key: "libtorrent.upload_rate_limit", section: "downloads", kind: Kind::Int { lo: 0, hi: 10_000_000, unit: "KB/s" } },
    // Inherited from PicoTorrent and unused until now. Moving a finished
    // download out of the save path, and keeping partial files out of it.
    Setting { name: "move-completed", key: "move_completed_downloads", section: "downloads", kind: Kind::Bool },
    Setting { name: "move-completed-path", key: "move_completed_downloads_path", section: "downloads", kind: Kind::Dir },
    Setting { name: "incomplete-folder", key: "downloads.incomplete_enabled", section: "downloads", kind: Kind::Bool },
    Setting { name: "incomplete-path", key: "downloads.incomplete_path", section: "downloads", kind: Kind::Dir },
    Setting { name: "incomplete-extension", key: "downloads.incomplete_extension", section: "downloads", kind: Kind::Bool },

    // --- Share limits ----------------------------------------------------
    // Off by default: the inherited ratio limit is 200 and nothing read it
    // before, so without this switch every upgrade would start enforcing it.
    Setting { name: "share-limits", key: "queue.share_limit_enabled", section: "share_limits", kind: Kind::Bool },
    // Hundredths, because that is how the inherited libtorrent key stores it.
    Setting { name: "share-ratio-limit", key: "libtorrent.share_ratio_limit", section: "share_limits", kind: Kind::Int { lo: 0, hi: 1_000_000, unit: "hundredths (200 = ratio 2.00), 0 = no limit" } },
    Setting { name: "seed-time-limit", key: "queue.seed_time_limit", section: "share_limits", kind: Kind::Int { lo: -1, hi: 525_600, unit: "minutes, -1 = no limit" } },
    Setting { name: "share-limit-action", key: "queue.share_limit_action", section: "share_limits", kind: Kind::Choice(SHARE_ACTIONS) },

    // --- Watched folder --------------------------------------------------
    Setting { name: "watch-folder", key: "watch.enabled", section: "watch", kind: Kind::Bool },
    Setting { name: "watch-path", key: "watch.path", section: "watch", kind: Kind::Dir },
    Setting { name: "watch-start", key: "watch.start", section: "watch", kind: Kind::Bool },

    // --- Alternative speed limits ----------------------------------------
    Setting { name: "alt-speed", key: "speed.alt_enabled", section: "speed", kind: Kind::Bool },
    Setting { name: "alt-download-rate", key: "speed.alt_download_rate", section: "speed", kind: Kind::Int { lo: 0, hi: 10_000_000, unit: "KB/s" } },
    Setting { name: "alt-upload-rate", key: "speed.alt_upload_rate", section: "speed", kind: Kind::Int { lo: 0, hi: 10_000_000, unit: "KB/s" } },
    Setting { name: "alt-speed-schedule", key: "speed.schedule_enabled", section: "speed", kind: Kind::Bool },
    Setting { name: "alt-speed-from", key: "speed.schedule_from", section: "speed", kind: Kind::Int { lo: 0, hi: 1439, unit: "minutes past midnight" } },
    Setting { name: "alt-speed-to", key: "speed.schedule_to", section: "speed", kind: Kind::Int { lo: 0, hi: 1439, unit: "minutes past midnight" } },
    Setting { name: "alt-speed-days", key: "speed.schedule_days", section: "speed", kind: Kind::Int { lo: 0, hi: 127, unit: "bitmask, Monday = 1" } },

    // --- Connection ------------------------------------------------------
    Setting { name: "listen-address", key: "", section: "connection", kind: Kind::ListenAddress },
    Setting { name: "listen-port", key: "", section: "connection", kind: Kind::ListenPort },
    Setting { name: "dht", key: "libtorrent.enable_dht", section: "connection", kind: Kind::Bool },
    Setting { name: "lsd", key: "libtorrent.enable_lsd", section: "connection", kind: Kind::Bool },
    Setting { name: "upnp", key: "libtorrent.enable_upnp", section: "connection", kind: Kind::Bool },
    Setting { name: "utp", key: "libtorrent.enable_utp", section: "connection", kind: Kind::Bool },
    Setting { name: "pex", key: "libtorrent.enable_pex", section: "connection", kind: Kind::Bool },
    Setting { name: "geoip", key: "geoip.enabled", section: "connection", kind: Kind::Bool },
    Setting { name: "ipfilter", key: "ipfilter.enabled", section: "connection", kind: Kind::Bool },
    Setting { name: "ipfilter-path", key: "ipfilter.file_path", section: "connection", kind: Kind::Text },
    Setting { name: "encrypt-incoming", key: "libtorrent.require_incoming_encryption", section: "connection", kind: Kind::Bool },
    Setting { name: "encrypt-outgoing", key: "libtorrent.require_outgoing_encryption", section: "connection", kind: Kind::Bool },
    Setting { name: "anonymous-mode", key: "libtorrent.anonymous_mode", section: "connection", kind: Kind::Bool },

    // --- Proxy -----------------------------------------------------------
    Setting { name: "bind-interface", key: "network.bind_interface", section: "proxy", kind: Kind::Text },
    Setting { name: "strict-network", key: "network.strict", section: "proxy", kind: Kind::Bool },
    Setting { name: "proxy-type", key: "libtorrent.proxy_type", section: "proxy", kind: Kind::Index(PROXY_TYPES) },
    Setting { name: "proxy-host", key: "libtorrent.proxy_host", section: "proxy", kind: Kind::Text },
    Setting { name: "proxy-port", key: "libtorrent.proxy_port", section: "proxy", kind: Kind::Int { lo: 1, hi: 65535, unit: "" } },
    Setting { name: "proxy-username", key: "libtorrent.proxy_username", section: "proxy", kind: Kind::Text },
    // Stored in the clear, because a SOCKS password has to be replayed to the
    // proxy and there is nothing to hash it into - but never READ back, so it
    // does not travel to a browser on every settings load. Treat the settings
    // database itself as a secret.
    Setting { name: "proxy-password", key: "libtorrent.proxy_password", section: "proxy", kind: Kind::Secret },
    Setting { name: "proxy-hostnames", key: "libtorrent.proxy_hostnames", section: "proxy", kind: Kind::Bool },
    Setting { name: "proxy-peers", key: "libtorrent.proxy_peers", section: "proxy", kind: Kind::Bool },
    Setting { name: "proxy-trackers", key: "libtorrent.proxy_trackers", section: "proxy", kind: Kind::Bool },

    // --- Web interface ---------------------------------------------------
    Setting { name: "web-enabled", key: "webui.enabled", section: "web_interface", kind: Kind::Bool },
    Setting { name: "web-bind", key: "webui.bind_address", section: "web_interface", kind: Kind::Required },
    Setting { name: "web-port", key: "webui.port", section: "web_interface", kind: Kind::Int { lo: 1, hi: 65535, unit: "" } },
    Setting { name: "web-username", key: "webui.username", section: "web_interface", kind: Kind::Required },
    Setting { name: "web-tls-mode", key: "webui.tls_mode", section: "web_interface", kind: Kind::Choice(TLS_MODES) },
    Setting { name: "web-cert", key: "webui.tls_cert_path", section: "web_interface", kind: Kind::File },
    Setting { name: "web-key", key: "webui.tls_key_path", section: "web_interface", kind: Kind::File },
    Setting { name: "web-qbittorrent-api", key: "webui.qbittorrent_api", section: "web_interface", kind: Kind::Bool },
    Setting { name: "web-auth-max-failures", key: "webui.auth_max_failures", section: "web_interface", kind: Kind::Int { lo: 0, hi: 1000, unit: "attempts" } },
    Setting { name: "web-auth-window", key: "webui.auth_window", section: "web_interface", kind: Kind::Int { lo: 1, hi: 86400, unit: "seconds" } },
    Setting { name: "web-auth-block", key: "webui.auth_block", section: "web_interface", kind: Kind::Int { lo: 1, hi: 604800, unit: "seconds" } },

    // Advanced. Ranges match webui::Limits::load, which clamps on the way out too.
];

/// The `--set` / `--get` half of `--help`, in the configured language.
///
/// Flag and setting NAMES stay English - they are what you type. Only the
/// prose around them is translated.
pub fn usage(tr: &Translator) -> String {
    format!(
        concat!(
            "{}\n",
            "\n",
            "  nanotorrent --list-settings       {}\n",
            "  nanotorrent --get NAME            {}\n",
            "  nanotorrent --set NAME VALUE      {}\n",
            "\n",
            "{}\n",
            "\n",
            "{}",
        ),
        tr.i18n("cli_prefs_header"),
        tr.i18n("cli_flag_list_settings"),
        tr.i18n("cli_flag_get"),
        tr.i18n("cli_flag_set"),
        tr.i18n("cli_bool_note"),
        tr.i18n("cli_applies_note"),
    )
}

/// Every settable name, for `--help`.
///
/// Generated from [`SETTINGS`] rather than written out, so a setting cannot be
/// added without appearing here. It reads no values, because `--help` runs
/// before the database is opened - `--list-settings` is the one that shows
/// what each is currently set to.
pub fn settings_help(tr: &Translator) -> String {
    let width = SETTINGS.iter().map(|s| s.name.len()).max().unwrap_or(0);
    let mut out = format!("{}\n\n", tr.i18n("cli_settings_header"));
    for s in SETTINGS {
        out.push_str(&format!(
            "  {:width$}  {} ({})\n",
            s.name,
            tr.i18n(&help_key(s)),
            accepts(s, tr),
            width = width
        ));
    }
    out
}

/// `#rrggbb` (the `#` optional) as its three components.
pub fn parse_color(text: &str) -> Option<(u8, u8, u8)> {
    let hex = text.trim().strip_prefix('#').unwrap_or(text.trim());
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    Some((byte(0)?, byte(2)?, byte(4)?))
}

/// What a colour field lets through as it is typed: one leading "#" (added if
/// missing) and up to six hex digits, lowercased. Anything else is dropped.
pub fn clean_color_input(text: &str) -> String {
    let digits: String = text
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(6)
        .collect::<String>()
        .to_ascii_lowercase();
    if digits.is_empty() && !text.contains('#') {
        String::new()
    } else {
        format!("#{digits}")
    }
}

/// A colour pasted in one of the usual spellings - "#A371F7", "a371f7",
/// "0xa371f7", "#fff", "rgb(163, 113, 247)" - as "#a371f7".
pub fn pasted_color(text: &str) -> Option<String> {
    let t = text.trim();
    let rgb = t.strip_prefix("rgb(").or_else(|| t.strip_prefix("rgba("));
    if let Some(inner) = rgb.and_then(|r| r.strip_suffix(')')) {
        let parts: Vec<u8> = inner
            .split([',', ' ', '/'])
            .filter(|p| !p.is_empty())
            .take(3)
            .map(|p| p.parse().ok())
            .collect::<Option<_>>()?;
        let [r, g, b] = parts[..] else { return None };
        return Some(format!("#{r:02x}{g:02x}{b:02x}"));
    }
    let hex = t
        .strip_prefix('#')
        .or_else(|| t.strip_prefix("0x"))
        .or_else(|| t.strip_prefix("0X"))
        .unwrap_or(t);
    if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let hex = match hex.len() {
        6 => hex.to_owned(),
        3 => hex.chars().flat_map(|c| [c, c]).collect(),
        _ => return None,
    };
    Some(format!("#{}", hex.to_ascii_lowercase()))
}

/// What a colour field holds after an edit from `old` to `new`: a whole colour
/// pasted in replaces what was there - pasted onto "#ff00ff" it would
/// otherwise lose to the digits already in front of it - and anything else is
/// cleaned as typed.
pub fn color_after_edit(old: &str, new: &str) -> String {
    let (o, n): (Vec<char>, Vec<char>) = (old.chars().collect(), new.chars().collect());
    let front = o.iter().zip(&n).take_while(|(a, b)| a == b).count();
    let room = o.len().min(n.len()) - front;
    let back = o.iter().rev().zip(n.iter().rev()).take(room).take_while(|(a, b)| a == b).count();
    let inserted: String = n[front..n.len() - back].iter().collect();
    if inserted.chars().count() > 1
        && let Some(color) = pasted_color(&inserted)
    {
        return color;
    }
    clean_color_input(new)
}

/// The locale key holding a setting's description.
///
/// Derived from the name rather than stored, so adding a setting cannot leave
/// its description behind - `i18n` humanises a key it has never seen, which is
/// visible enough in `--help` to get noticed.
fn help_key(s: &Setting) -> String {
    format!("cli_set_{}", s.name.replace('-', "_"))
}

/// A setting described so a UI can build the right control for it, without
/// knowing what [`Kind`] is.
///
/// The web interface renders its Preferences drawer from these. Keeping the
/// mapping here means a new Kind is handled in one place rather than in every
/// front end that grew a switch on it.
#[derive(Default)]
pub struct Field {
    /// One of: bool, int, text, dir, choice.
    pub kind: &'static str,
    /// Allowed values, for `choice`. Empty otherwise.
    pub options: Vec<String>,
    /// What to SHOW for each option, when that differs from the value itself -
    /// a language picker reads "Nederlands", not "nl-NL". Empty when the values
    /// are their own labels.
    pub labels: Vec<String>,
    pub min: Option<i64>,
    pub max: Option<i64>,
    /// Shown next to a number, e.g. "KB/s". Empty when there is none.
    pub unit: &'static str,
}

pub fn field(s: &Setting) -> Field {
    let plain = |kind| Field {
        kind,
        ..Default::default()
    };
    let choice = |v: &[&str]| Field {
        kind: "choice",
        options: v.iter().map(|s| String::from(*s)).collect(),
        ..Default::default()
    };
    let int = |lo, hi, unit| Field {
        kind: "int",
        min: Some(lo),
        max: Some(hi),
        unit,
        ..Default::default()
    };

    match &s.kind {
        Kind::Bool => plain("bool"),
        Kind::Int { lo, hi, unit } => int(*lo, *hi, unit),
        Kind::Text | Kind::Secret | Kind::ListenAddress | Kind::File | Kind::Required => {
            plain("text")
        }
        Kind::Dir => plain("dir"),
        Kind::Color => plain("color"),
        Kind::Choice(v) | Kind::Index(v) | Kind::Persist(v) => choice(v),
        // The picker is worth more than free text here: a typo in a locale
        // code is rejected, and the list is exactly what this build embeds.
        // Endonyms, like the desktop picker: someone looking for their own
        // language is looking for "Nederlands", not for "nl-NL".
        Kind::Locale => Field {
            kind: "choice",
            options: crate::ui::translator::EMBEDDED_LANGS
                .iter()
                .map(|(l, _)| String::from(*l))
                .collect(),
            labels: crate::ui::translator::EMBEDDED_LANGS
                .iter()
                .map(|(l, _)| String::from(crate::ui::translator::endonym(l)))
                .collect(),
            ..Default::default()
        },
        Kind::ListenPort => int(1, 65535, ""),
    }
}

/// The locale key holding a setting's description, for callers outside this
/// module - the web interface labels its controls with the same text `--help`
/// prints.
pub fn description(s: &Setting, tr: &Translator) -> String {
    tr.i18n(&help_key(s))
}

pub fn find(name: &str) -> Option<&'static Setting> {
    SETTINGS.iter().find(|s| s.name == name)
}

/// The current value, rendered the way `--set` would accept it back.
pub fn show(cfg: &Configuration, s: &Setting) -> String {
    // Missing and empty both read as "(unset)".
    let or_unset =
        |v: Option<String>| v.filter(|v| !v.is_empty()).unwrap_or_else(|| String::from("(unset)"));
    match &s.kind {
        Kind::Bool => cfg.get_bool(s.key).to_string(),
        Kind::Int { .. } => or_unset(cfg.get_int(s.key).map(|v| v.to_string())),
        Kind::Text
        | Kind::Color
        | Kind::Dir
        | Kind::File
        | Kind::Locale
        | Kind::Choice(_)
        | Kind::Required => or_unset(cfg.get_string(s.key)),
        // Whether there is one, and nothing more. This is the only reader -
        // the desktop's Preferences dialog fills its field from the
        // configuration directly, so it still shows the real value to someone
        // already sitting at the machine.
        Kind::Secret => or_unset(
            cfg.get_string(s.key)
                .filter(|v| !v.is_empty())
                .map(|_| String::from(SECRET_SET)),
        ),
        Kind::Index(names) => {
            let i = cfg.get_int(s.key).unwrap_or(0).max(0) as usize;
            names.get(i).map(|n| String::from(*n)).unwrap_or_else(|| String::from("(unknown)"))
        }
        Kind::Persist(_) => or_unset(cfg.get_persistent(s.key)),
        Kind::ListenAddress => {
            or_unset(cfg.get_listen_interfaces().first().map(|i| i.address.clone()))
        }
        Kind::ListenPort => {
            or_unset(cfg.get_listen_interfaces().first().map(|i| i.port.to_string()))
        }
    }
}

/// What this setting accepts, for the listing.
fn accepts(s: &Setting, tr: &Translator) -> String {
    match &s.kind {
        Kind::Bool => String::from("true|false"),
        Kind::Int { lo, hi, unit } => {
            if unit.is_empty() {
                format!("{lo}-{hi}")
            } else {
                format!("{lo}-{hi} {unit}")
            }
        }
        Kind::Text | Kind::Secret | Kind::Required => tr.i18n("cli_accepts_text"),
        Kind::Dir => tr.i18n("cli_accepts_dir"),
        // Not translated: it is the notation, the same in every language.
        Kind::Color => String::from("#rrggbb|\"\""),
        Kind::Locale => tr.i18n("cli_accepts_locale"),
        Kind::Choice(v) | Kind::Index(v) | Kind::Persist(v) => v.join("|"),
        Kind::ListenAddress => tr.i18n("cli_accepts_address"),
        Kind::ListenPort => String::from("1-65535"),
        Kind::File => tr.i18n("cli_accepts_file"),
    }
}

/// Refuse a value that is not one of `names`, naming them all.
fn one_of(s: &Setting, names: &[&str], value: &str) -> Result<()> {
    anyhow::ensure!(
        names.contains(&value),
        "{} must be one of: {}",
        s.name,
        names.join(", ")
    );
    Ok(())
}

/// `on` / `off` and their usual spellings - for `--set` and `--webui`/`--plugins`
/// alike. `None` for anything else.
pub fn on_off(value: &str) -> Option<bool> {
    match value {
        "true" | "on" | "1" | "yes" => Some(true),
        "false" | "off" | "0" | "no" => Some(false),
        _ => None,
    }
}

pub fn set(cfg: &Configuration, s: &Setting, value: &str, tr: &Translator) -> Result<()> {
    match &s.kind {
        Kind::Bool => {
            let Some(on) = on_off(value) else {
                anyhow::bail!("{} takes true or false", s.name)
            };
            cfg.set(s.key, &on);
        }
        Kind::Int { lo, hi, .. } => {
            let v: i64 = value
                .trim()
                .parse()
                .ok()
                .filter(|v| (*lo..=*hi).contains(v))
                .with_context(|| format!("{} must be a number between {lo} and {hi}", s.name))?;
            cfg.set(s.key, &v);
        }
        Kind::Text => cfg.set(s.key, &value),
        Kind::Color => {
            let value = value.trim();
            let v = if value.is_empty() {
                String::new()
            } else {
                let (r, g, b) = parse_color(value).with_context(|| {
                    format!("{} takes a colour like #a371f7, or nothing for the default", s.name)
                })?;
                format!("#{r:02x}{g:02x}{b:02x}")
            };
            cfg.set(s.key, &v);
        }
        Kind::Secret => {
            // The mask is not a password. Sending back what `show` printed is
            // what a client replaying a whole settings blob does, and it must
            // leave the stored value alone rather than replace it with "(set)".
            if value != SECRET_SET {
                cfg.set(s.key, &value);
            }
        }
        Kind::Dir => {
            // Empty clears it, the same way Kind::Text does. Without this there
            // was no way to unset an optional folder - the watched folder and
            // the incomplete folder both need one, and "type a path you do not
            // want" is not an answer.
            anyhow::ensure!(
                value.is_empty() || std::path::Path::new(value).is_dir(),
                // Checked now rather than at startup, where a typo would show
                // up as torrents landing somewhere unexpected.
                "{value} is not an existing directory"
            );
            cfg.set(s.key, &value);
        }
        Kind::File => {
            // Now rather than at startup, where a typo would only show up as
            // the interface silently not coming back after a restart.
            anyhow::ensure!(
                std::path::Path::new(value).is_file(),
                "{value} is not an existing file"
            );
            cfg.set(s.key, &value);
        }
        Kind::Locale => {
            anyhow::ensure!(
                crate::ui::translator::EMBEDDED_LANGS
                    .iter()
                    .any(|(l, _)| l.eq_ignore_ascii_case(value)),
                "{value} is not a language this build ships"
            );
            cfg.set(s.key, &value);
        }
        Kind::Choice(names) => {
            one_of(s, names, value)?;
            cfg.set(s.key, &value);
        }
        Kind::Index(names) => {
            let i = names
                .iter()
                .position(|n| *n == value)
                .with_context(|| format!("{} must be one of: {}", s.name, names.join(", ")))?;
            cfg.set(s.key, &(i as i64));
        }
        Kind::Persist(names) => {
            one_of(s, names, value)?;
            cfg.set_persistent(s.key, value);
        }
        Kind::ListenAddress | Kind::ListenPort => {
            let mut iface = cfg
                .get_listen_interfaces()
                .into_iter()
                .next()
                .context("no listen interface is configured")?;
            if matches!(s.kind, Kind::ListenPort) {
                iface.port = value
                    .trim()
                    .parse()
                    .ok()
                    .filter(|p| (1..=65535).contains(p))
                    .context("listen-port must be a number between 1 and 65535")?;
            } else {
                anyhow::ensure!(!value.trim().is_empty(), "listen-address must not be empty");
                iface.address = String::from(value);
            }
            cfg.upsert_listen_interface(&iface);
        }
        Kind::Required => {
            anyhow::ensure!(!value.trim().is_empty(), "{} must not be empty", s.name);
            if s.key == "webui.bind_address" && value != "127.0.0.1" && value != "::1" {
                println!("{}", tr.i18n1("cli_web_exposed_note", value));
            }
            cfg.set(s.key, &value);
        }
    }
    Ok(())
}

fn list(cfg: &Configuration, tr: &Translator) -> String {
    let width = SETTINGS.iter().map(|s| s.name.len()).max().unwrap_or(0);
    let mut out = String::from("Setting");
    out.push_str(&" ".repeat(width.saturating_sub(7) + 2));
    out.push_str("Value             What it does (accepted values)\n");
    for s in SETTINGS {
        let value = show(cfg, s);
        out.push_str(&format!(
            "{:width$}  {:<17} {} ({})\n",
            s.name,
            value,
            tr.i18n(&help_key(s)),
            accepts(s, tr),
            width = width
        ));
    }
    out.push_str("\n--get NAME shows one of these; --set NAME VALUE changes it.\n");
    out
}

/// Returns `Ok(true)` when a flag was handled and the process should exit.
pub fn handle(args: &[String]) -> Result<bool> {
    let Some(flag) = args.first().map(String::as_str) else {
        return Ok(false);
    };
    if !matches!(flag, "--list-settings" | "--get" | "--set") {
        return Ok(false);
    }

    let env = Environment::create();
    let cfg = Configuration::new(crate::core::dbcli::open(&env)?);
    let tr = crate::load_translator(&env, &cfg);

    match flag {
        "--list-settings" => print!("{}", list(&cfg, &tr)),
        "--get" => {
            let name = args.get(1).map(String::as_str).context(usage(&tr))?;
            let s = find(name).with_context(|| {
                format!("{}\n\n{}", tr.i18n1("cli_unknown_setting", name), usage(&tr))
            })?;
            println!("{}", show(&cfg, s));
        }
        "--set" => {
            let (name, value) = match (args.get(1), args.get(2)) {
                (Some(n), Some(v)) => (n.as_str(), v.as_str()),
                _ => anyhow::bail!("{}", usage(&tr)),
            };
            let s = find(name).with_context(|| {
                format!("{}\n\n{}", tr.i18n1("cli_unknown_setting", name), usage(&tr))
            })?;
            set(&cfg, s, value, &tr)?;
            println!("{name} = {}", show(&cfg, s));
            println!("{}", tr.i18n("cli_applies_note"));
        }
        _ => unreachable!("guarded by the matches! above"),
    }

    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The proxy password is stored in the clear - it is replayed to the
    /// proxy, so there is nothing to hash it into - but it is never read back
    /// through `show`, which is what `GET /api/settings` serves to a browser.
    #[test]
    fn a_secret_setting_writes_but_does_not_read_back() {
        let db = std::sync::Arc::new(crate::core::database::Database::open_in_memory().unwrap());
        db.migrate().unwrap();
        let cfg = crate::core::configuration::Configuration::new(db);

        let secret = SETTINGS
            .iter()
            .find(|s| s.name == "proxy-password")
            .expect("proxy-password is a setting");
        assert!(matches!(secret.kind, Kind::Secret), "and it is a secret");

        assert_eq!(show(&cfg, secret), "(unset)", "nothing set yet");

        let tr = Translator::load(std::path::Path::new("does-not-exist"), crate::DEFAULT_LOCALE);
        set(&cfg, secret, "hunter2", &tr).expect("writes");
        assert_eq!(
            cfg.get_string(secret.key).unwrap_or_default(),
            "hunter2",
            "the proxy still gets the real password"
        );
        assert_eq!(show(&cfg, secret), SECRET_SET, "but nobody reads it back");

        // The round trip a client makes when it saves every field it loaded.
        set(&cfg, secret, SECRET_SET, &tr).expect("accepted");
        assert_eq!(
            cfg.get_string(secret.key).unwrap_or_default(),
            "hunter2",
            "sending the mask back must not overwrite the password with it"
        );

        // Clearing still works: empty is a value, the mask is not.
        set(&cfg, secret, "", &tr).expect("clears");
        assert_eq!(show(&cfg, secret), "(unset)");
    }

    /// A setting whose description was never added to en-US shows up in
    /// `--help` as a humanised key ("Cli set web max body"), which is ugly but
    /// easy to miss. Catch it here instead.
    #[test]
    fn every_setting_has_an_english_description() {
        let english: serde_json::Value = serde_json::from_str(
            crate::ui::translator::EMBEDDED_LANGS
                .iter()
                .find(|(l, _)| *l == crate::DEFAULT_LOCALE)
                .expect("en-US is embedded")
                .1,
        )
        .expect("en-US parses");
        for s in SETTINGS {
            let key = help_key(s);
            assert!(
                english.get(&key).is_some(),
                "{} has no {key} string in en-US",
                s.name
            );
        }
    }

    #[test]
    fn colors_parse_and_are_stored_lowercase() {
        assert_eq!(parse_color("#A371f7"), Some((0xa3, 0x71, 0xf7)));
        assert_eq!(parse_color(" a371f7 "), Some((0xa3, 0x71, 0xf7)));
        for bad in ["", "#a371f", "#a371f7ff", "#gg0000", "red", "#+12345"] {
            assert_eq!(parse_color(bad), None, "{bad:?}");
        }
        assert_eq!(clean_color_input("A3z7#1F7ff"), "#a371f7");
        assert_eq!(clean_color_input("#"), "#");
        assert_eq!(clean_color_input("xyz"), "");
        assert_eq!(clean_color_input(""), "");

        for (pasted, want) in [
            ("#A371F7", "#a371f7"),
            ("  a371f7\n", "#a371f7"),
            ("0xA371F7", "#a371f7"),
            ("#fff", "#ffffff"),
            ("rgb(163, 113, 247)", "#a371f7"),
            ("rgba(163,113,247,0.5)", "#a371f7"),
            ("rgb(163 113 247 / 50%)", "#a371f7"),
        ] {
            assert_eq!(pasted_color(pasted).as_deref(), Some(want), "{pasted:?}");
        }
        for not in ["", "#a371f", "red", "rgb(300, 0, 0)", "rgb(1, 2)"] {
            assert_eq!(pasted_color(not), None, "{not:?}");
        }
        // A paste onto a colour replaces it, wherever the cursor was.
        assert_eq!(color_after_edit("#ff00ff", "#ff00ff#A371F7"), "#a371f7");
        assert_eq!(color_after_edit("#ff00ff", "#A371F7#ff00ff"), "#a371f7");
        assert_eq!(color_after_edit("#ff00ff", "#ff0rgb(1, 2, 3)0ff"), "#010203");
        // Typing, and pasting something that is not a colour, is cleaned.
        assert_eq!(color_after_edit("#12", "#12a"), "#12a");
        assert_eq!(color_after_edit("#12", "#12zz"), "#12");
        assert_eq!(color_after_edit("", "hello"), "#e");
    }

    #[test]
    fn every_name_is_unique_and_lookupable() {
        let mut names: Vec<&str> = SETTINGS.iter().map(|s| s.name).collect();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total, "duplicate setting name");

        for s in SETTINGS {
            assert!(find(s.name).is_some(), "{} is not findable", s.name);
            // A name with an underscore would be a database key that leaked
            // into the CLI; the flags are all hyphenated.
            assert!(!s.name.contains('_'), "{} should use hyphens", s.name);
        }
    }

    fn cfg() -> Configuration {
        let db = std::sync::Arc::new(crate::core::database::Database::open_in_memory().unwrap());
        db.migrate().unwrap();
        Configuration::new(db)
    }

    fn english() -> Translator {
        Translator::load(std::path::Path::new("does-not-exist"), crate::DEFAULT_LOCALE)
    }

    /// Set `name` to `value` through the same path `--set` and the web drawer
    /// take, and read it back the way `--get` shows it.
    fn round_trip(cfg: &Configuration, name: &str, value: &str) -> Result<String> {
        let s = find(name).expect("a real setting");
        set(cfg, s, value, &english())?;
        Ok(show(cfg, s))
    }

    /// Every kind takes the values it documents and shows them back in the
    /// form `--set` would accept again - which is what makes `--get` output
    /// safe to feed back in a script.
    #[test]
    fn every_kind_stores_what_it_accepts_and_shows_it_back() {
        let cfg = cfg();
        let dir = std::env::temp_dir();
        let dir = dir.to_str().unwrap();
        // A file made here rather than one from the source tree, which a test
        // binary run on another machine does not have.
        let made = std::env::temp_dir().join(format!("nt-cli-kinds-{}.pem", std::process::id()));
        std::fs::write(&made, "").unwrap();
        let file = made.to_str().unwrap().to_owned();

        for (name, value, shown) in [
            ("dht", "off", "false"),
            ("dht", "yes", "true"),
            ("dht", "0", "false"),
            ("dht", "on", "true"),
            ("low-disk-limit", " 42 ", "42"),
            ("seed-time-limit", "-1", "-1"),
            ("ipfilter-path", "/etc/ipfilter.dat", "/etc/ipfilter.dat"),
            ("ipfilter-path", "", "(unset)"),
            ("color-error", "#A371F7", "#a371f7"),
            ("color-error", "a371f7", "#a371f7"),
            ("color-error", "  ", "(unset)"),
            ("save-path", dir, dir),
            ("watch-path", "", "(unset)"),
            ("web-cert", &file, &file),
            ("language", "nl-NL", "nl-NL"),
            ("theme", "dark", "dark"),
            ("proxy-type", "http-password", "http-password"),
            ("proxy-type", "none", "none"),
            ("close-action", "minimize", "minimize"),
            ("listen-address", "::", "::"),
            ("listen-port", " 51413", "51413"),
            ("web-username", "admin", "admin"),
            ("web-bind", "127.0.0.1", "127.0.0.1"),
        ] {
            assert_eq!(round_trip(&cfg, name, value).unwrap(), shown, "{name} = {value:?}");
        }

        // Index kinds are stored as the position, which is what the session
        // reads - not as the name.
        round_trip(&cfg, "proxy-type", "socks5").unwrap();
        assert_eq!(cfg.get_int("libtorrent.proxy_type"), Some(2));
        // Persist kinds live in their own table, not in `setting`.
        round_trip(&cfg, "close-action", "exit").unwrap();
        assert_eq!(cfg.get_persistent("ui.close_action").as_deref(), Some("exit"));
        // The listen interface is one row in its own table, edited in place.
        let ifaces = cfg.get_listen_interfaces();
        assert_eq!(ifaces.len(), 1);
        assert_eq!((ifaces[0].address.as_str(), ifaces[0].port), ("::", 51413));
        let _ = std::fs::remove_file(made);
    }

    /// A value a setting does not accept is refused with a reason that names
    /// the setting, and the stored value is left as it was.
    #[test]
    fn a_refused_value_says_why_and_changes_nothing() {
        let cfg = cfg();
        for (name, value, reason) in [
            ("dht", "maybe", "dht takes true or false"),
            ("low-disk-limit", "101", "low-disk-limit must be a number between 0 and 100"),
            ("low-disk-limit", "ten", "between 0 and 100"),
            ("seed-time-limit", "-2", "between -1 and 525600"),
            ("color-error", "purple", "color-error takes a colour like #a371f7"),
            ("save-path", "/definitely/not/here", "is not an existing directory"),
            ("web-cert", "/definitely/not/here.pem", "is not an existing file"),
            ("web-cert", "", "is not an existing file"),
            ("language", "xx-XX", "xx-XX is not a language this build ships"),
            ("theme", "pink", "theme must be one of: system, light, dark"),
            ("proxy-type", "socks6", "proxy-type must be one of: none, socks4"),
            ("close-action", "explode", "close-action must be one of: ask, minimize, exit"),
            ("listen-port", "0", "listen-port must be a number between 1 and 65535"),
            ("listen-port", "65536", "between 1 and 65535"),
            ("listen-address", " ", "listen-address must not be empty"),
            ("web-username", "", "web-username must not be empty"),
        ] {
            let s = find(name).unwrap();
            let before = show(&cfg, s);
            let err = set(&cfg, s, value, &english())
                .expect_err(&format!("{name} = {value:?} was accepted"))
                .to_string();
            assert!(err.contains(reason), "{name} = {value:?}: {err}");
            assert_eq!(show(&cfg, s), before, "{name} changed after a refusal");
        }
    }

    /// With no listen interface there is nothing to edit, and saying so beats
    /// inventing one.
    #[test]
    fn a_listen_setting_needs_a_listen_interface() {
        let db = std::sync::Arc::new(crate::core::database::Database::open_in_memory().unwrap());
        db.migrate().unwrap();
        db.with(|c| c.execute("DELETE FROM listen_interface", [])).unwrap();
        let cfg = Configuration::new(db);
        let s = find("listen-port").unwrap();
        assert_eq!(show(&cfg, s), "(unset)");
        let err = set(&cfg, s, "6881", &english()).unwrap_err().to_string();
        assert!(err.contains("no listen interface is configured"), "{err}");
    }

    /// An index outside the list - a database written by a newer build - is
    /// shown as unknown rather than panicking or showing the wrong protocol.
    #[test]
    fn an_index_out_of_range_reads_as_unknown() {
        let cfg = cfg();
        cfg.set("libtorrent.proxy_type", &99i64);
        assert_eq!(show(&cfg, find("proxy-type").unwrap()), "(unknown)");
        cfg.set("libtorrent.proxy_type", &-3i64);
        assert_eq!(show(&cfg, find("proxy-type").unwrap()), "none", "negative clamps to the first");
    }

    /// The web drawer builds its controls from `field`, so each kind has to
    /// map to the control that can hold its values - a choice with every
    /// option, a number with its range.
    #[test]
    fn every_kind_maps_to_a_control_that_fits_it() {
        let kind = |name| field(find(name).unwrap());

        assert_eq!(kind("dht").kind, "bool");
        assert_eq!(kind("save-path").kind, "dir");
        assert_eq!(kind("color-error").kind, "color");
        for name in ["ipfilter-path", "proxy-password", "listen-address", "web-cert", "web-bind"] {
            assert_eq!(kind(name).kind, "text", "{name}");
        }

        let n = kind("download-rate-limit");
        assert_eq!((n.kind, n.min, n.max, n.unit), ("int", Some(0), Some(10_000_000), "KB/s"));
        let n = kind("listen-port");
        assert_eq!((n.kind, n.min, n.max), ("int", Some(1), Some(65535)));

        for (name, options) in [
            ("theme", THEMES),
            ("proxy-type", PROXY_TYPES),
            ("close-action", CLOSE_ACTIONS),
        ] {
            let f = kind(name);
            assert_eq!(f.kind, "choice", "{name}");
            assert_eq!(f.options, options.iter().map(|o| o.to_string()).collect::<Vec<_>>(), "{name}");
            assert!(f.labels.is_empty(), "{name}: the values are their own labels");
        }

        // Languages are offered by their own name, one label per code.
        let lang = kind("language");
        assert_eq!(lang.kind, "choice");
        assert_eq!(lang.options.len(), crate::ui::translator::EMBEDDED_LANGS.len());
        assert_eq!(lang.labels.len(), lang.options.len());
        let nl = lang.options.iter().position(|o| o == "nl-NL").expect("nl-NL is offered");
        assert_eq!(lang.labels[nl], "Nederlands");
    }

    /// `--help` lists every setting, each with its description and what it
    /// accepts, in one aligned column.
    #[test]
    fn the_settings_help_lists_each_setting_with_what_it_accepts() {
        let tr = english();
        let help = settings_help(&tr);
        let width = SETTINGS.iter().map(|s| s.name.len()).max().unwrap();
        for s in SETTINGS {
            let line = help
                .lines()
                .find(|l| l.starts_with(&format!("  {:width$}  ", s.name)))
                .unwrap_or_else(|| panic!("{} is not in --help", s.name));
            assert!(line.contains(&description(s, &tr)), "{line}");
            assert!(line.ends_with(&format!("({})", accepts(s, &tr))), "{line}");
        }
        for (name, accepted) in [
            ("dht", "true|false"),
            ("web-port", "1-65535"),
            ("download-rate-limit", "0-10000000 KB/s"),
            ("color-error", "#rrggbb|\"\""),
            ("theme", "system|light|dark"),
            ("listen-port", "1-65535"),
            ("save-path", "an existing directory"),
            ("web-cert", "an existing file"),
            ("language", "a locale code"),
            ("listen-address", "an address"),
            ("proxy-password", "text"),
        ] {
            assert_eq!(accepts(find(name).unwrap(), &tr), accepted, "{name}");
        }
    }

    /// `--list-settings` shows every setting with its current value - the
    /// secret as set-or-not only.
    #[test]
    fn the_listing_shows_current_values_but_not_secrets() {
        let cfg = cfg();
        let tr = english();
        set(&cfg, find("proxy-password").unwrap(), "hunter2", &tr).unwrap();
        set(&cfg, find("dht").unwrap(), "false", &tr).unwrap();

        let out = list(&cfg, &tr);
        assert!(!out.contains("hunter2"), "the listing shows the proxy password");
        let row = |name: &str| {
            out.lines()
                .find(|l| l.starts_with(&format!("{name} ")))
                .unwrap_or_else(|| panic!("{name} is not listed"))
                .to_owned()
        };
        assert!(row("proxy-password").contains(SECRET_SET), "{}", row("proxy-password"));
        assert!(row("dht").contains(" false "), "{}", row("dht"));
        assert_eq!(out.lines().count(), SETTINGS.len() + 3, "a header, every setting, a footer");
    }

    /// Anything that is not one of its flags is left for the next handler -
    /// in particular a torrent path, and no arguments at all.
    #[test]
    fn handle_ignores_what_is_not_its_flag() {
        for args in [&[][..], &["file.torrent"], &["--webui", "on"], &["--settings"]] {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            assert!(!handle(&args).unwrap(), "{args:?} was taken");
        }
    }

    #[test]
    fn only_the_table_less_kinds_may_have_an_empty_key() {
        for s in SETTINGS {
            let elsewhere = matches!(s.kind, Kind::ListenAddress | Kind::ListenPort);
            assert_eq!(
                s.key.is_empty(),
                elsewhere,
                "{} has the wrong key/kind pairing",
                s.name
            );
        }
    }
}
