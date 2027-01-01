//! The UI: one window, built from `.slint` markup, on Windows, Linux and
//! macOS. It replaced the original Win32 front end in v0.2.0.
//!
//! The markup declares the widget tree and the bindings between widgets; this
//! module is the other half - it fills the models, answers the callbacks the
//! markup raises, and owns the dialogs. Nothing here draws.
//!
//! # Threading
//!
//! Unlike the web interface, no `spawn_blocking` dance is needed here.
//! `Session`'s methods are synchronous with `Runtime::block_on` inside them,
//! which panics only when called *from* a runtime thread - and Slint's event
//! loop is a plain thread, exactly as the Win32 message loop is. Calling
//! `session.pause()` straight from a callback is correct.
//!
//! # Known limitation: the context menu
//!
//! Right-clicking a second torrent while the menu is open dismisses the menu
//! rather than moving it there, so it takes a second right-click. Windows moves
//! it in one. A Slint `PopupWindow` captures the pointer while open, whatever
//! its close policy, so the click never reaches the other row - `no-auto-close`
//! was tried and only risked a menu that would not go away.
//!
//! Matching Windows means making the popup window-sized with a transparent
//! scrim over everything, catching the click there, and mapping its y back to a
//! row index through the ListView's `viewport-y` and the 26px row height. That
//! is worth doing, and it is not worth doing before the dialogs exist.
//!
//! # Refresh
//!
//! A 1 s `slint::Timer`, mirroring the `AnimationTimer` in mainwindow.rs. The
//! whole model is rebuilt each tick rather than diffed: `ListView` culls to the
//! viewport, so the cost is bounded by what is on screen, and 5,000 rows
//! measured ~50 ms to build in the spike. The Win32 list has to diff because it
//! holds a real `LVITEM` per row and repaints on any write.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use slint::{Model, ModelRc, SharedString, VecModel};

use crate::AppContext;
use crate::bittorrent::session::{self, AddParams, AddTorrentSource, QueueMove, Session};
use crate::bittorrent::torrentstatus::{State, TorrentStatus};
use crate::core::utils;
use crate::ui::format;
use crate::ui::translator::Translator;

slint::include_modules!();

#[cfg(test)]
mod behaviour;
#[cfg(test)]
mod shots;
#[cfg(test)]
mod desktop_clipboard;

/// Matches the .desktop file name that packaging installs, which is how
/// Wayland compositors find the window icon. See docs/BUILDING.md.
/// Reverse-DNS, and the desktop file, icon and AppStream metainfo are all
/// named by it. This value must match their names exactly or Wayland cannot
/// connect the window to them, and the icon falls back to a generic one.
///
/// The executable is still plain `nanotorrent`; only the application identity
/// is reverse-DNS.
const APP_ID: &str = "org.nanotorrent.NanoTorrent";

mod flags;
#[cfg(target_os = "macos")]
mod macos_open;
mod modal;
mod pluginwindow;
mod searchwindow;
#[cfg(target_os = "linux")]
mod wayland_icon;

// One UI update every two seconds is sufficient for transfer-rate text, ETA,
// and the chart. More importantly, it halves the number of full list-model
// replacements and associated redraw opportunities while a transfer is active.
const UI_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Draw with Skia on the CPU, unless a caller explicitly chose a backend.
///
/// Slint offers FemtoVG (the default, OpenGL), Skia, and a software
/// rasteriser. FemtoVG was what pinned the GPU here, and a torrent client
/// idling in the background has no business holding a GPU context open: this
/// is a list repainted about once a second, not a game.
///
/// **`winit-skia-software`, not `winit-skia`.** Plain `winit-skia` asks Skia
/// for its best surface, and Skia's own candidate list is OpenGL, then wgpu,
/// then software - so it took the GPU after all, which was the thing being
/// avoided. Measured on a box where OpenGL fails, plain `winit-skia` does not
/// give up and fall to software; it maps Vulkan and every driver installed.
/// The `-software` suffix pins Skia's CPU rasteriser and it maps none of
/// them.
///
/// Skia's CPU rasteriser rather than `winit-software`, which is the obvious
/// answer and the wrong one: that renderer does not pick up the display's
/// scale factor the way the others do, so on a HiDPI screen the whole window
/// comes out mis-scaled. `SLINT_SCALE_FACTOR` can force it, but that is a
/// number this application would have to guess per monitor. Skia keeps both
/// the scale factor and the text quality.
///
/// It also removes a way to fail. Asking for OpenGL means a machine without
/// it has nowhere to go, and the AppImage catalog's test harness runs each
/// build under `firejail --net=none` with only Xvfb - no GL at all.
///
/// `SLINT_BACKEND` is still honoured when it is already set, so
/// `winit-femtovg`, `winit-skia` and `winit-software` remain available to
/// anyone who wants to compare.
///
/// `--renderer` for this run, else `ui.renderer` ("cpu" or "gpu"), and
/// SLINT_BACKEND over both. Has to run before the first Slint component is
/// created, which is what picks the backend.
fn select_default_renderer(cfg: Option<&crate::core::configuration::Configuration>) {
    if std::env::var_os("SLINT_BACKEND").is_none() {
        let choice = crate::RENDERER_FLAG
            .get()
            .cloned()
            .or_else(|| cfg.and_then(|c| c.get_string("ui.renderer")))
            .unwrap_or_default();
        let backend = if choice == "gpu" {
            // Skia's best GPU surface - wgpu over Direct3D 12, Metal or Vulkan,
            // then OpenGL on Linux - and its software rasteriser by itself when
            // none comes up. The low-power adapter: on a machine with two GPUs,
            // a list repainted once a second has no business waking the big one.
            if std::env::var_os("WGPU_POWER_PREF").is_none() {
                // SAFETY: still single-threaded here; nothing else reads the
                // environment concurrently.
                unsafe { std::env::set_var("WGPU_POWER_PREF", "low") };
            }
            "winit-skia"
        } else {
            "winit-skia-software"
        };
        let _ = RUNNING_RENDERER.set(if choice == "gpu" { choice } else { String::from("cpu") });
        tracing::info!("renderer: {backend}");
        // SAFETY: as above.
        unsafe { std::env::set_var("SLINT_BACKEND", backend) };
    }
    modal::install_backend();
}

/// The renderer this run uses ("cpu" or "gpu"), when NanoTorrent picked it -
/// unset when SLINT_BACKEND chose. Preferences compares a new choice with it.
static RUNNING_RENDERER: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Says a start on the GPU renderer is under way. A driver that crashes on the
/// first frame takes the process with it before any window can say so - seen
/// in a Windows VM whose Direct3D 12 is vkd3d-proton, 0xC0000005 - and "gpu"
/// is a saved choice, so every start after would die the same way. Written
/// before the first window; gone a few seconds after the main window is first
/// shown (see [`gpu_trial_shown`]), or once the program has ended normally.
/// Still there at the next start, it means the last one died on the GPU, and
/// [`gpu_fallback`] puts the CPU renderer back.
const GPU_TRIAL: &str = "renderer-gpu.trial";

/// This run's [`GPU_TRIAL`] file, while there is one.
static GPU_TRIAL_FILE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// The main window is up: a driver that cannot draw it has crashed by the time
/// this fires, so the trial has passed. Not a rendering notifier - Skia calls
/// those only for surfaces that expose their graphics API, and its wgpu surface,
/// the one "gpu" means on Windows, does not. Called on every show; harmless twice.
fn gpu_trial_shown() {
    if let Some(path) = GPU_TRIAL_FILE.get().cloned() {
        slint::Timer::single_shot(std::time::Duration::from_secs(3), move || {
            let _ = std::fs::remove_file(&path);
        });
    }
}

/// Back to the CPU renderer if the last start on the GPU never drew a frame.
fn gpu_fallback(cfg: &crate::core::configuration::Configuration, profile: &std::path::Path) {
    let trial = profile.join(GPU_TRIAL);
    if std::fs::remove_file(&trial).is_ok() && cfg.get_string("ui.renderer").as_deref() == Some("gpu") {
        tracing::warn!("the last start on the GPU renderer never drew a frame; using the CPU renderer");
        cfg.set("ui.renderer", &String::from("cpu"));
    }
}

/// The [`GPU_TRIAL`] file for this run, removed when dropped - an ordinary
/// return or a panic, never a crash, which is the point.
struct GpuTrial(std::path::PathBuf);

impl Drop for GpuTrial {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Set when the user asked to restart; main.rs starts the new copy after this
/// one has shut down.
pub static RESTART: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A finished create-torrent run: the .torrent's bytes or why it failed, the
/// source it hashed, and whether to add it to the session.
type CreateRun = (Result<Vec<u8>, String>, std::path::PathBuf, bool);

/// Everything the callbacks need, kept in one `Rc` so each closure clones a
/// single handle rather than five.
struct Ui {
    session: Arc<Session>,
    cfg: Arc<crate::core::configuration::Configuration>,
    /// The same connection `cfg` reads through. Held for the one thing that
    /// needs the database itself rather than a setting in it: turning
    /// encryption on and off from the Database tab.
    db: Arc<crate::core::database::Database>,
    /// Swapped in place when the language changes, so every later lookup
    /// sees the new one. A plain Translator would have to be cloned into each
    /// closure, freezing the language those closures were built with.
    tr: RefCell<Translator>,
    /// Info hashes of the selected rows, in the order the list shows them.
    /// The Win32 list keeps this in the control; here the model owns it.
    selected: RefCell<HashSet<String>>,
    /// Anchor for shift-extend, as an index into the last rendered order.
    anchor: RefCell<usize>,
    /// Sort column and direction; None means the session's own order.
    sort: Cell<Option<(usize, bool)>>,
    /// The Peers tab's sort column and direction; None is address order.
    peer_sort: Cell<Option<(usize, bool)>>,
    /// The three filters the Win32 list also composes: a named PQL filter, a
    /// live one typed into the console, and a label. All must pass.
    active_filter: RefCell<Option<crate::ui::filters::TorrentFilter>>,
    console_filter: RefCell<Option<crate::ui::filters::TorrentFilter>>,
    active_label: RefCell<Option<i32>>,
    /// The rows behind what is on screen, so a callback can map an index to a
    /// torrent without asking the session again.
    rows: RefCell<Vec<TorrentStatus>>,

    /// The torrent the details panel is currently filled from, so a refresh
    /// tick can tell "same torrent, new numbers" from "a different torrent was
    /// selected" - only the second needs the loading veil.
    detail_hash: RefCell<Option<String>>,
    /// The plugins' column as last shown: `None` before the first look,
    /// `Some(None)` while no plugin has one, otherwise its caption.
    plugin_column: RefCell<Option<Option<String>>>,
    /// The torrent the plugins were last asked to describe on the Plugins
    /// tab, so they are asked once per torrent rather than once a second.
    plugin_details_asked: RefCell<String>,
    /// Folders shut in the details Files tab, by full path.
    ///
    /// Here rather than in the model because that list is rebuilt from the
    /// session once a second, and a fold kept in it would spring open on the
    /// next tick. Not cleared when the selected torrent changes: the key is a
    /// path, and two torrents that share a folder name are far more likely to
    /// be two seasons of the same thing than a coincidence worth guarding.
    detail_collapsed: RefCell<HashSet<String>>,
    /// One minute of `(down, up)` samples for the toolbar chart, oldest
    /// first. Filled by the same one-second tick that refreshes the list,
    /// so the chart costs no timer of its own.
    rates: RefCell<std::collections::VecDeque<(i64, i64)>>,
    /// Arguments forwarded by a second instance, polled on the refresh tick.
    ipc: Option<crate::ipc::Server>,
    /// Torrent lifecycle events, drained on the refresh tick. Replaces
    /// Session::take_completions: detection now runs on the session's own
    /// timer, so it happens whether or not this window is here to poll.
    events: RefCell<std::sync::mpsc::Receiver<crate::bittorrent::session::SessionEvent>>,
    /// Peer country lookups, loaded in the background at startup - the same
    /// database the Win32 peers list uses.
    geoip: Arc<crate::core::geoip::GeoIp>,
    /// Decoded country flags, filled in as peers from new countries appear.
    flags: flags::Flags,
    /// Kept alive while open. Hidden rather than dropped when dismissed -
    /// dropping a window from inside its own callback is asking for trouble,
    /// and the next open replaces it anyway.
    magnet_dialog: RefCell<Option<AddMagnetDialog>>,
    prefs_dialog: RefCell<Option<PreferencesDialog>>,
    about_dialog: RefCell<Option<AboutDialog>>,
    cli_help_dialog: RefCell<Option<CliHelpDialog>>,
    update_dialog: RefCell<Option<UpdateDialog>>,
    /// Where a finished update check leaves its report.
    update_slot: crate::updatechecker::Slot,
    create_dialog: RefCell<Option<CreateTorrentDialog>>,
    /// Where a background create-torrent run leaves its result.
    create_slot: Arc<std::sync::Mutex<Option<CreateRun>>>,
    env: Arc<crate::core::environment::Environment>,
    torrent_dialog: RefCell<Option<AddTorrentDialog>>,
    close_prompt: RefCell<Option<RemoveDialog>>,
    /// The one-time "shall I encrypt the database?" question.
    db_prompt: RefCell<Option<ConfirmDialog>>,
    remove_dialog: RefCell<Option<RemoveDialog>>,
    rename_dialog: RefCell<Option<RenameDialog>>,
    /// "The folder could not be renamed: keep the new name or go back?"
    rename_prompt: RefCell<Option<ConfirmDialog>>,
    /// "Restart now?" after the renderer was changed in Preferences.
    restart_prompt: RefCell<Option<ConfirmDialog>>,
    pico_dialog: RefCell<Option<PicoImportDialog>>,
    migrate_dialog: RefCell<Option<MigrateProgressDialog>>,
    /// True while a migration's torrents are still arriving. The per-add
    /// toasts are suppressed for its duration: it adds hundreds at a time and
    /// reports its own total at the end, so one toast per UI tick is noise.
    ///
    /// NOT cleared when the worker finishes. `add_torrent` returns as soon as
    /// the engine accepts a torrent and the `TorrentAdded` event follows
    /// later, so a run of a few hundred is still draining events seconds
    /// after it reported itself done - and those were toasting. It is cleared
    /// by the first drain that finds nothing left, once `migrate_done` is set.
    migrating: Arc<std::sync::atomic::AtomicBool>,
    /// The worker has finished; the events may not have.
    migrate_done: Arc<std::sync::atomic::AtomicBool>,
    /// Consecutive drains that found nothing, once the worker is done.
    ///
    /// One quiet drain is not enough and that was the bug: the worker returns
    /// long before the engine has emitted its `TorrentAdded` events, so the
    /// very first drain after it finishes is quiet simply because the backlog
    /// has not started arriving. Any drain that sees something resets this.
    migrate_quiet: Cell<u8>,
    /// Torrents and magnets waiting for the Add dialog. argv can name several,
    /// and only one dialog is shown at a time. A link's metadata is fetched
    /// while the dialog is open, not before.
    pending: RefCell<Vec<AddTorrentSource>>,
    /// What the open Add dialog is showing, so metadata arriving for one of
    /// its magnets can be put in front of it. `None` when no dialog is open.
    add_batch: RefCell<Option<Rc<AddBatch>>>,
    /// Where magnets being resolved for the Add dialog leave their metadata.
    magnet_slot: Arc<std::sync::Mutex<Vec<crate::bittorrent::session::MagnetOutcome>>>,
    /// Set once the window exists, so a dialog can push a setting back into it
    /// (the theme) without the caller having to thread the window through.
    main: RefCell<Option<slint::Weak<MainWindow>>>,
    /// The tray icon. Holding it here is what keeps it alive - dropping the
    /// handle removes the icon - and lets a language change refresh its menu,
    /// since it owns its own copy of the `L` global.
    tray: RefCell<Option<Tray>>,
    /// The running web interface, so Preferences can restart it in place.
    web: RefCell<Option<actix_web::dev::ServerHandle>>,
    /// Whether the main window is currently blocked by a dialog. Held here so
    /// the poll and the dismiss path share one view of it and cannot each
    /// re-apply what the other already did.
    blocked: Cell<bool>,
}

impl Ui {
    /// Hashes to act on: the selection, or nothing if there is none.
    fn targets(&self) -> Vec<String> {
        let selected = self.selected.borrow();
        self.rows
            .borrow()
            .iter()
            .filter(|r| selected.contains(&r.info_hash))
            .map(|r| r.info_hash.clone())
            .collect()
    }

    /// Label id -> name, rebuilt from the database on each call.
    ///
    /// Not cached: labels change from Preferences, and a stale map shows a
    /// torrent under a name that no longer exists.
    fn labels(&self) -> HashMap<i32, String> {
        self.cfg
            .get_labels()
            .into_iter()
            .map(|l| (l.id, l.name))
            .collect()
    }
}

/// One torrent as the UI shows it: PicoTorrent's 16 columns, including its
/// dash-when-paused rules, then the Downloaded and Uploaded totals.
fn to_row(status: &TorrentStatus, tr: &Translator, selected: bool) -> Row {
    let paused = matches!(
        status.state,
        State::DownloadingPaused | State::UploadingPaused | State::DownloadingQueued | State::UploadingQueued
    );
    let dash = || SharedString::from("-");

    Row {
        name: status.name.as_str().into(),
        // 1-based for display; queue_position is stored 0-based.
        queue: (status.queue_position + 1).to_string().into(),
        size: utils::to_human_file_size(status.total_wanted).into(),
        remaining: utils::to_human_file_size(status.total_wanted_remaining).into(),
        status: format::state_text(tr, status).into(),
        progress: status.progress,
        eta: if paused {
            dash()
        } else {
            format::eta_text(status).into()
        },
        dl: if paused {
            dash()
        } else {
            format::speed_text(status.download_payload_rate).into()
        },
        ul: if paused {
            dash()
        } else {
            format::speed_text(status.upload_payload_rate).into()
        },
        availability: if paused || status.availability <= 0.0 {
            dash()
        } else {
            format!("{:.2}", status.availability).into()
        },
        ratio: format!("{:.2}", status.ratio).into(),
        seeds: if paused {
            dash()
        } else {
            format!("{} ({})", status.seeds_current, status.seeds_total).into()
        },
        peers: if paused {
            dash()
        } else {
            format!("{} ({})", status.peers_current, status.peers_total).into()
        },
        added: format::date_text(&status.added_on).into(),
        completed: format::opt_date_text(&status.completed_on).into(),
        label: status.label_name.as_str().into(),
        // Totals, not rates: kept across restarts, so never dashed.
        downloaded: utils::to_human_file_size(status.all_time_download).into(),
        uploaded: utils::to_human_file_size(status.all_time_upload).into(),
        // Filled in by `refresh`, which holds the plugins' column.
        plugin: SharedString::new(),
        selected,
        // Queued wears its paused counterpart's colour and icon: the colour
        // table stops at 7, and 8 and 9 are the bars' and the selection's.
        state: match status.state {
            State::DownloadingQueued => State::DownloadingPaused,
            State::UploadingQueued => State::UploadingPaused,
            s => s,
        } as i32,
    }
}

/// Build the window, wire everything to the session, and run the event loop
/// until the window closes.
///
/// Returns only when the UI is done, so the caller can shut the session down
/// afterwards.
/// The main window's own title, without the speeds that may go in front.
fn window_title() -> String {
    format!(
        "NanoTorrent {} (build {})",
        crate::buildinfo::version(),
        crate::buildinfo::build_stamp()
    )
}

pub fn run(ctx: AppContext) -> anyhow::Result<()> {
    // The theme before the first window, so it is created in it.
    modal::remember_theme(&theme_id(&ctx.cfg));
    gpu_fallback(&ctx.cfg, &ctx.env.get_application_data_path());
    select_default_renderer(Some(&ctx.cfg));
    // Held to the end of `run`: dropped there, it removes the file.
    let _gpu_trial = (RUNNING_RENDERER.get().map(String::as_str) == Some("gpu")).then(|| {
        let path = ctx.env.get_application_data_path().join(GPU_TRIAL);
        let _ = std::fs::write(&path, "");
        let _ = GPU_TRIAL_FILE.set(path.clone());
        GpuTrial(path)
    });
	let window = MainWindow::new().map_err(|e| {
        // winit's own words for a missing display server are "neither
        // WAYLAND_DISPLAY nor WAYLAND_SOCKET nor DISPLAY is set", which names
        // what is absent but not why or what to do about it.
        let no_display = cfg!(unix)
            && std::env::var_os("DISPLAY").is_none()
            && std::env::var_os("WAYLAND_DISPLAY").is_none();
        let hint = if no_display {
            concat!(
                "\n\nNo display server was found. This build needs a graphical session:\n",
                "  - over SSH: use `ssh -X`, or run it at the machine itself\n",
                "  - under sudo: use `sudo -E` (it does not need root anyway)\n",
                "  - from a text console: switch back to the desktop session\n",
                "On a machine with no desktop at all, run it with --headless instead\n",
                "and use the web interface.",
            )
        } else {
            ""
        };
        anyhow::anyhow!("failed to create the Slint window: {e}{hint}")
    })?;

    // AFTER MainWindow::new, not before: creating the component is what
    // initialises the Slint backend, and without one this returns NoPlatform
    // and does nothing. It only has to happen before the window is SHOWN,
    // which is much later, so this is early enough.
    //
    // It matters because Wayland has no protocol for a client to set its own
    // window icon - `icon:` in the markup is a no-op there. The compositor
    // matches this app id against an installed .desktop file and takes the
    // Icon= from that instead, so getting it wrong means a generic icon on
    // every window. Harmless on Windows and macOS.
    //
    // Logged at warn: it used to be debug, which is why this failing went
    // unnoticed until the icon was wrong on a real Wayland desktop.
    if let Err(err) = slint::set_xdg_app_id(APP_ID) {
        tracing::warn!("could not set the xdg app id ({APP_ID}): {err}");
    }

    // Also after MainWindow::new, which is what creates winit's application
    // delegate, and before the event loop runs: a .torrent double-clicked in
    // the Finder arrives as an event on that delegate, not as an argument.
    #[cfg(target_os = "macos")]
    macos_open::install();

    // Before the plugin host starts, so a plugin that draws its window from a
    // top-level statement finds somewhere to draw it.
    pluginwindow::install(&window);

    window.set_window_title(window_title().into());

    let ui = Rc::new(Ui {
        session: ctx.session.clone(),
        cfg: ctx.cfg.clone(),
        db: ctx.db.clone(),
        tr: RefCell::new(ctx.translator.clone()),
        selected: RefCell::new(HashSet::new()),
        anchor: RefCell::new(0),
        detail_collapsed: RefCell::new(HashSet::new()),
        sort: Cell::new(None),
        peer_sort: Cell::new(None),
        active_filter: RefCell::new(None),
        console_filter: RefCell::new(None),
        active_label: RefCell::new(None),
        rows: RefCell::new(Vec::new()),
        detail_hash: RefCell::new(None),
        plugin_column: RefCell::new(None),
        plugin_details_asked: RefCell::new(String::new()),
        rates: RefCell::new(std::collections::VecDeque::with_capacity(SPARK_SAMPLES)),
        ipc: ctx.ipc,
        // Subscribed before the first refresh tick, so a torrent that finishes
        // during startup still raises its notification.
        events: RefCell::new(ctx.session.subscribe()),
        geoip: ctx.geoip.clone(),
        flags: flags::Flags::default(),
        magnet_dialog: RefCell::new(None),
        prefs_dialog: RefCell::new(None),
        about_dialog: RefCell::new(None),
        cli_help_dialog: RefCell::new(None),
        update_dialog: RefCell::new(None),
        update_slot: ctx.update_slot.clone(),
        create_dialog: RefCell::new(None),
        create_slot: Arc::new(std::sync::Mutex::new(None)),
        env: ctx.env.clone(),
        torrent_dialog: RefCell::new(None),
        pending: RefCell::new(Vec::new()),
        add_batch: RefCell::new(None),
        magnet_slot: Arc::new(std::sync::Mutex::new(Vec::new())),
        main: RefCell::new(None),
        tray: RefCell::new(None),
        web: RefCell::new(ctx.web.clone()),
        blocked: Cell::new(false),
        close_prompt: RefCell::new(None),
        db_prompt: RefCell::new(None),
        remove_dialog: RefCell::new(None),
        rename_dialog: RefCell::new(None),
        rename_prompt: RefCell::new(None),
        restart_prompt: RefCell::new(None),
        pico_dialog: RefCell::new(None),
        migrate_dialog: RefCell::new(None),
        migrating: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        migrate_done: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        migrate_quiet: Cell::new(0),
    });

    let model: Rc<VecModel<Row>> = Rc::new(VecModel::from(Vec::new()));
    window.set_rows(ModelRc::from(model.clone()));

    wire_selection(&window, &ui, &model);
    wire_actions(&window, &ui);
    apply_columns(&window, &ui);

    *ui.main.borrow_mut() = Some(window.as_weak());
    // Every visible string in the markup is `L.s("key")`. Wired before the
    // window is shown so the first paint is already translated.
    wire_translations(&window, &ui);

    // The Migrate-from submenu. Detected once at startup: somebody who
    // installs qBittorrent while NanoTorrent is running is not a case worth a
    // filesystem watcher.
    {
        use crate::core::migrate::Source;
        let names: Vec<SharedString> = Source::ALL.iter().map(|s| s.label().into()).collect();
        let found: Vec<bool> = Source::ALL.iter().map(|s| s.detect().is_some()).collect();
        window.set_migrate_names(ModelRc::new(VecModel::from(names)));
        window.set_migrate_found(ModelRc::new(VecModel::from(found)));
    }

    {
        let (w, u) = (window.as_weak(), ui.clone());
        window.on_migrate(move |index| {
            let Some(window) = w.upgrade() else { return };
            let Some(source) = crate::core::migrate::Source::ALL.get(index as usize) else {
                return;
            };
            open_migrate(&window, &u, *source);
        });
    }

    // A plugin's window is created on demand, long after this, so it cannot be
    // wired here - it is given the lookup to use when it makes one.
    pluginwindow::set_translator({
        let u = ui.clone();
        Rc::new(move |key: &str| ui_string(&u.tr.borrow(), key))
    });

    // Clicking any value in the detail tabs copies it. Reached through a
    // global so the cells do not each need wiring where they are used.
    {
        let (w, u) = (window.as_weak(), ui.clone());
        window.global::<Clip>().on_copy(move |text| {
            if let Some(window) = w.upgrade() {
                copy_to_clipboard(&window, &u, text.to_string());
            }
        });
    }
    wire_filters(&window, &ui, &model);
    accept_dropped_files(&window, &ui);

    // Populate before the first paint so the window never flashes empty.
    refresh(&window, &ui, &model);

    // Registered here, not inside install_tray: without a close handler the
    // window would hide on X and `run_event_loop_until_quit` would keep an
    // invisible process alive, so a tray that failed to build must not take
    // this with it.
    {
        let (u, w) = (ui.clone(), window.as_weak());
        window
            .window()
            .on_close_requested(move || match w.upgrade() {
                Some(window) => request_close(&window, &u),
                None => slint::CloseRequestResponse::HideWindow,
            });
    }

    install_tray(&window, &ui);
    let tray_visible = Cell::new(ui.cfg.get_bool("show_in_notification_area"));

    // A separate, faster timer for the modal guard. Polling beats touching
    // every show()/hide() site: it cannot get stuck with the window disabled
    // after a dialog closes by some path that forgot to unblock, and 100ms is
    // below noticing.
    let modal_timer = slint::Timer::default();
    {
        let (w, u) = (window.as_weak(), ui.clone());
        let away = Cell::new(true);
        let scale = Cell::new(window.window().scale_factor());
        modal_timer.start(
            slint::TimerMode::Repeated,
			std::time::Duration::from_millis(100),
            move || {
                let Some(window) = w.upgrade() else { return };
                // A safety net now, not the main path: dismiss() does the
                // unblocking in the right order, and this only catches a
                // dialog closed by some route that did not go through it.
                set_modal(&u, any_dialog_open(&u, &window));
                // Back from minimised or the tray: repaint all of it. The
                // Skia software renderer redraws only what changed and copies
                // only that to the screen, trusting the window to have kept
                // the rest - and Windows throws a window's pixels away when
                // it has been minimised for long, so a restored window showed
                // whatever had been behind it wherever nothing had changed.
                // Slint has no public "repaint everything", so this flips a
                // near-invisible full-window overlay (`repaint-all`).
                // The same on a move to a screen with another scaling: the
                // parts that had not changed stayed drawn at the old scale.
                let handle = window.window();
                let gone = handle.is_minimized() || !handle.is_visible();
                let rescaled = scale.replace(handle.scale_factor()) != handle.scale_factor();
                if (away.replace(gone) && !gone) || rescaled {
                    window.set_repaint_all(!window.get_repaint_all());
                }
            },
        );
    }

    // Where the window was last seen while it was visible and neither
    // minimised nor maximised, written out when the application ends. Read on
    // the tick rather than at exit, because at exit it may be in the tray or
    // minimised - Windows parks a minimised window at -32000,-32000.
    let geometry: Rc<Cell<Option<Geometry>>> = Rc::new(Cell::new(None));
    let timer = slint::Timer::default();
    {
        let geometry = geometry.clone();
        let (w, ui, model) = (window.as_weak(), ui.clone(), model.clone());
        timer.start(
            slint::TimerMode::Repeated,
            UI_REFRESH_INTERVAL,
            move || {
                // A second instance forwards its argv here rather than
                // opening a second window - see ipc::init.
                if let Some(forwarded) = ui.ipc.as_ref().and_then(|s| s.try_recv().ok()) {
                    // Raise first, and even with nothing forwarded. Launching
                    // the app a second time IS a request to see it, and doing
                    // nothing is indistinguishable from failing to start -
                    // especially when the window is minimised to the tray.
                    if let Some(window) = w.upgrade() {
                        restore(&window);
                    }
                    handle_params(&ui, &forwarded);
                }
                poll_create_torrent(&ui);
                poll_magnets(&ui);
                poll_update(&ui);
                if let Some(window) = w.upgrade() {
                    if let Some(tray) = ui.tray.borrow().as_ref() {
                        // Only on a change: show()/hide() re-register with the
                        // shell, so calling them every tick would churn the
                        // icon once a second.
                        let want = ui.cfg.get_bool("show_in_notification_area");
                        if tray_visible.replace(want) != want {
                            show_tray(tray, want);
                        }
                    }
                    poll_minimize_to_tray(&window, &ui);
                    refresh(&window, &ui, &model);
                    let handle = window.window();
                    if handle.is_visible() && !handle.is_minimized() {
                        let maximized = handle.is_maximized();
                        let (pos, size) = (handle.position(), handle.size());
                        geometry.set(Some(match geometry.get() {
                            // Maximised: keep the size it will come back to.
                            Some(g) if maximized => Geometry { maximized, ..g },
                            _ => Geometry { x: pos.x, y: pos.y, w: size.width, h: size.height, maximized },
                        }));
                    }
                }
            },
        );
    }

    crate::core::autostart::sync(&ui.cfg);
    if !crate::RESET_WINDOW_FLAG.load(std::sync::atomic::Ordering::Relaxed) {
        restore_geometry(&window, &ui.cfg);
    }
    // Only a start by the login item honours ui.startup_window; anything
    // else always shows the window.
    let startup = if crate::AUTOSTART_FLAG.load(std::sync::atomic::Ordering::Relaxed) {
        ui.cfg.get_string("ui.startup_window").unwrap_or_default()
    } else {
        String::new()
    };
    // Tray only while there is a tray icon to bring it back from; without one
    // a hidden window would be a running program nobody can reach.
    let to_tray = startup == "tray" && ui.tray.borrow().is_some() && ui.cfg.get_bool("show_in_notification_area");
    if to_tray {
        tracing::info!("started at login: in the notification area only");
    } else {
        window
            .show()
            .map_err(|e| anyhow::anyhow!("failed to show the Slint window: {e}"))?;
        gpu_trial_shown();
        modal::theme_title_bar(&window, &theme_id(&ui.cfg));
        if matches!(startup.as_str(), "minimized" | "tray") {
            modal::once_created(window.as_weak(), |w| {
                use slint::winit_030::WinitWindowAccessor;
                w.window().with_winit_window(|w| w.set_minimized(true));
            });
        }
    }

    // Torrents named on the command line: once the main window is there, so
    // the Add dialog opens over it rather than beneath it.
    if to_tray {
        handle_params(&ui, &ctx.args);
    } else {
        let (u, args) = (ui.clone(), ctx.args.clone());
        modal::once_created(window.as_weak(), move |_| handle_params(&u, &args));
    }

    // The one-time encryption question, asked only when there is something to
    // ask about: a database that is still plain, and nobody having answered
    // yet. Delayed so it arrives over a drawn window rather than an empty one.
    //
    // Not asked of a portable copy on Windows. There the key is bound to this
    // Windows account, so encrypting would make the profile unreadable on the
    // next machine it is carried to - suggesting it would be suggesting the
    // one setting that defeats the point of portable. Preferences > Database
    // still has the switch for anyone who wants it anyway.
    let portable_on_windows = cfg!(windows) && ui.env.is_portable();
    if !ui.cfg.get_bool("database.encryption_prompted")
        && !ui.db.is_encrypted()
        && !portable_on_windows
    {
        let u = ui.clone();
        slint::Timer::single_shot(std::time::Duration::from_millis(600), move || {
            open_db_prompt(&u);
        });
    }

    // Open a dialog straight away, for screenshotting one without driving the
    // menus. Dialog layout is the one thing here that neither the compiler nor
    // a test can check, and every round of "does it fit now?" otherwise costs a
    // human. Off unless the variable is set.
    //
    // Any menu action works - "preferences", "create", "about", "cli-help" -
    // and "check-update" is worth knowing too: it is the only path that
    // reports "no update available".
    if let Ok(which) = std::env::var("NANOTORRENT_OPEN_DIALOG") {
        let w = window.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_millis(400), move || {
            if let Some(window) = w.upgrade() {
                window.invoke_action(which.into());
            }
        });
    }

    #[cfg(test)]
    shots::attach(&window, &ui, &model);

    let result = slint::run_event_loop_until_quit()
        .map_err(|e| anyhow::anyhow!("Slint event loop failed: {e}"));
    drop(modal_timer);
    if let Some(g) = geometry.get() {
        ui.cfg.set_persistent(GEOMETRY_KEY, &g.to_string());
    }
    result
}

/// `persistent_object` key for the main window's size and place.
const GEOMETRY_KEY: &str = "ui.window_geometry";

/// The main window's size and position in physical pixels, and whether it
/// was maximised. Stored as `x,y,w,h,maximized`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Geometry {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    maximized: bool,
}

impl std::fmt::Display for Geometry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{},{},{},{},{}", self.x, self.y, self.w, self.h, self.maximized)
    }
}

impl std::str::FromStr for Geometry {
    type Err = ();
    /// Refuses what could not be a real window rather than restoring it: a
    /// size below what the layout fits in, or beyond any screen.
    fn from_str(s: &str) -> Result<Self, ()> {
        let p: Vec<&str> = s.split(',').collect();
        let [x, y, w, h, maximized] = p[..] else { return Err(()) };
        let g = Geometry {
            x: x.parse().map_err(drop)?,
            y: y.parse().map_err(drop)?,
            w: w.parse().map_err(drop)?,
            h: h.parse().map_err(drop)?,
            maximized: maximized.parse().map_err(drop)?,
        };
        let sane = (200..=16384).contains(&g.w)
            && (150..=16384).contains(&g.h)
            && (-16384..=32768).contains(&g.x)
            && (-16384..=32768).contains(&g.y);
        sane.then_some(g).ok_or(())
    }
}

/// Put the window back where it was. A position no monitor shows any more - a
/// second screen since unplugged - is dropped and the window keeps the size
/// only; `--reset-window` skips all of it for anything this cannot tell.
fn restore_geometry(window: &MainWindow, cfg: &crate::core::configuration::Configuration) {
    let Some(g) = cfg.get_persistent(GEOMETRY_KEY).and_then(|v| v.parse::<Geometry>().ok()) else {
        return;
    };
    let handle = window.window();
    handle.set_size(slint::PhysicalSize::new(g.w, g.h));
    // The title bar's corner has to be on a screen, or the window cannot be
    // dragged back.
    if utils::on_a_monitor(g.x + 40, g.y + 10) {
        handle.set_position(slint::PhysicalPosition::new(g.x, g.y));
    }
    if g.maximized {
        handle.set_maximized(true);
    }
}

/// The tray icon and what closing the window does while it is there.
///
/// Port of the tray half of mainwindow.rs: the icon follows
/// `show_in_notification_area`, minimising hides the window when
/// `minimize_to_notification_area` is also on, and closing consults
/// `ui.close_action` ("exit", "minimize" or "ask").
fn install_tray(window: &MainWindow, ui: &Rc<Ui>) {
    let tray = match Tray::new() {
        Ok(tray) => tray,
        Err(err) => {
            // A Linux desktop with no StatusNotifierItem host lands here. The
            // app carries on without an icon rather than refusing to start.
            tracing::error!("cannot create the tray icon: {err}");
            return;
        }
    };
    {
        // Not wire_translations: a SystemTrayIcon-rooted component has a
        // smaller generated API and does not implement ComponentHandle. It
        // still owns its own `L`, which is exactly why this is needed - both
        // menu items came up blank without it.
        let u = ui.clone();
        tray.global::<L>()
            .on_s(move |_revision, key| ui_string(&u.tr.borrow(), key.as_str()));
    }

    {
        let w = window.as_weak();
        tray.on_show_window(move || {
            if let Some(window) = w.upgrade() {
                restore(&window);
            }
        });
    }
    {
        let w = window.as_weak();
        tray.on_action(move |what| {
            if let Some(window) = w.upgrade() {
                window.invoke_action(what);
            }
        });
    }
    // Not the "exit" action: choosing Exit from the tray is already an
    // explicit decision, so it skips the close prompt.
    tray.on_exit(|| {
        let _ = slint::quit_event_loop();
    });

    // Built either way and merely shown or hidden by the setting, so toggling
    // it in Preferences takes effect without a restart. The refresh tick keeps
    // it in step.
    //
    // Shown only if wanted, and never hidden here: hide() on a SystemTrayIcon
    // that has not been shown panics inside Slint with "Constant property
    // being changed". That made unticking the setting a startup crash on every
    // subsequent launch, with no way back except editing the database - the
    // Preferences checkbox that caused it could not be reached to undo it.
    // A freshly built tray is already invisible, so there is nothing to undo.
    if ui.cfg.get_bool("show_in_notification_area") {
        show_tray(&tray, true);
    }
    *ui.tray.borrow_mut() = Some(tray);
}

/// Show or hide the tray icon.
///
/// A SystemTrayIcon has no `visible` property - show/hide is the whole API -
/// so the Preferences toggle routes through here rather than rebuilding it.
///
/// Only call this to CHANGE the state. `hide()` on a tray that was never shown
/// panics inside Slint; callers track what they last asked for (`tray_visible`
/// on the refresh tick) rather than calling it unconditionally.
fn show_tray(tray: &Tray, visible: bool) {
    let result = if visible { tray.show() } else { tray.hide() };
    if let Err(err) = result {
        tracing::error!("cannot change the tray icon visibility: {err}");
    }
}

/// How long a toast stays up.
///
/// Five seconds, set by the longest thing a toast has to say rather than the
/// shortest: a failed add is two wrapped lines explaining why, and 1.6s was
/// not enough to finish reading it. A confirmation shares the timer - it is a
/// non-blocking pill in the corner, so outstaying its welcome costs nothing,
/// whereas a message that vanishes mid-sentence costs the whole point of it.
const TOAST_DURATION: std::time::Duration = std::time::Duration::from_secs(5);

/// Show a transient confirmation at the bottom of the window.
///
/// One timer for every toast, restarted by each: a rapid second copy gets its
/// full five seconds rather than being cleared by the first one's timer.
///
/// `is_error` shows it in red, for something that did not work.
fn toast(window: &MainWindow, text: &str, is_error: bool) {
    thread_local! {
        static TIMER: slint::Timer = slint::Timer::default();
    }

    window.set_toast(text.into());
    window.set_toast_error(is_error);
    let weak = window.as_weak();
    TIMER.with(|t| {
        t.start(slint::TimerMode::SingleShot, TOAST_DURATION, move || {
            if let Some(window) = weak.upgrade() {
                window.set_toast(SharedString::new());
            }
        })
    });
}

/// One translated string, ready for Slint.
///
/// The JSON is authored for Win32 controls: CRLF line endings, and `&&`
/// for a literal ampersand. Neither means anything to Slint, and both show
/// up on screen if left in.
fn ui_string(tr: &Translator, key: &str) -> SharedString {
    // Win32 ampersand rules, left to right: `&&` is a literal ampersand and a
    // lone `&` marks the accelerator letter. Slint draws its own menus and has
    // no accelerators, so the marker is dropped - otherwise the bar reads
    // "&File &View &Help". CRLF goes too; the JSON is authored for Win32
    // controls and Slint draws the stray CR as a box.
    // The NUL stands in for `&&` while the lone ones are removed; no
    // translation contains one.
    //
    // Explorer is Windows-only: elsewhere the menu entry opens the folder in
    // whatever file manager the desktop uses (`utils::open_and_select`).
    #[cfg(not(windows))]
    let key = if key == "open_in_explorer" { "open_folder" } else { key };
    tr.i18n(key)
        .replace("&&", "\0")
        .replace('&', "")
        .replace('\0', "&")
        .replace("\r\n", "\n")
        .into()
}

/// Roughly how wide `text` renders in the list header, in logical pixels.
///
/// Slint exposes no text-measurement API, so this estimates from character
/// class: CJK and other full-width glyphs take about a full em, everything
/// else a bit over half. It only ever *widens* a column so a translated
/// caption is not clipped - `overflow: elide` still trims anything this
/// underestimates, so being approximate is safe.
fn caption_width(text: &str) -> f32 {
    const FONT_PX: f32 = 13.0;
    text.chars()
        .map(|c| {
            // The ranges that matter in practice: CJK ideographs, kana, Hangul
            // and full-width forms all advance a full em.
            let wide = matches!(c as u32,
                0x1100..=0x115F | 0x2E80..=0xA4CF | 0xAC00..=0xD7A3
                | 0xF900..=0xFAFF | 0xFE30..=0xFE6F | 0xFF00..=0xFF60 | 0xFFE0..=0xFFE6);
            if wide { FONT_PX } else { FONT_PX * 0.56 }
        })
        .sum()
}

/// Every sizeable list's columns: caption key and designed width, in the order
/// they are drawn. Indexed like `RESIZABLE_LISTS`.
///
/// "#", "DL" and "UL" are not keys but the captions themselves: they are the
/// same symbols in every locale the original ships.
///
/// Detail widths that used to be `horizontal-stretch: 1` get a real number
/// here - a column that can be dragged has to be a number the header and the
/// rows both read, and "whatever is left" is not one.
const COLUMNS: [&[(&str, f32)]; 4] = [
    &[
        ("name", 260.0),
        ("#", 44.0),
        ("size", 90.0),
        ("size_remaining", 120.0),
        ("status", 110.0),
        ("progress", 80.0),
        ("eta", 70.0),
        ("dl_speed", 90.0),
        ("ul_speed", 90.0),
        ("availability", 90.0),
        ("ratio", 60.0),
        ("seeds", 80.0),
        ("peers", 80.0),
        ("added_on", 130.0),
        ("completed_on", 130.0),
        ("label", 100.0),
        // Added after the rest, so saved widths and orders - keyed by these
        // ids - still mean the same columns. DEFAULT_ORDER shows them by the
        // speeds.
        ("downloaded", 110.0),
        ("uploaded", 110.0),
        // The plugins' column: shown only while a plugin has declared one,
        // and captioned with that plugin's title when there is just one.
        ("plugins", 140.0),
    ],
    &[
        ("name", 260.0),
        ("size", 110.0),
        ("progress", 110.0),
        ("priority", 90.0),
    ],
    &[
        ("address", 190.0),
        ("country", 200.0),
        ("status", 130.0),
        ("downloaded", 120.0),
        ("pieces", 80.0),
        // Added after the rest, so saved widths - keyed by position - still
        // mean the same columns.
        ("peer_client", 160.0),
        ("connection", 90.0),
        ("progress", 80.0),
        ("uploaded", 110.0),
    ],
    &[
        ("url", 300.0),
        ("status", 110.0),
        ("seeds", 60.0),
        ("leeches", 70.0),
        ("fails", 50.0),
        ("next_announce", 130.0),
    ],
];

/// How a peer's transport reads in the Peers tab: the engine's "tcp", "utp"
/// and "socks", as they are written elsewhere.
fn peer_connection(kind: &str) -> &str {
    match kind {
        "tcp" => "TCP",
        "utp" => "\u{3bc}TP",
        "socks" => "SOCKS",
        other => other,
    }
}

/// Every list whose columns can be sized, in the order the markup sends.
///
/// Also what identifies each list in `column_state`. PicoTorrent keyed the
/// same table by list, which is what lets the four of them keep separate
/// widths.
pub const RESIZABLE_LISTS: [&str; 4] = ["torrents", "files", "peers", "trackers"];

/// Widen every column to the widest thing in it - caption or cell.
///
/// This is what "optimal" means here: nothing is clipped and nothing is
/// padded. Measured from the rows the list is actually showing, so it answers
/// for the torrent in front of you rather than for a hypothetical one.
///
/// Capped at 600px because one absurd file name should not push every other
/// column off the panel; the column can still be dragged wider by hand.
fn fit_to_content(captions: &[SharedString], cells: &[Vec<String>]) -> Vec<f32> {
    const PADDING: f32 = 18.0;
    const MIN: f32 = 40.0;
    const MAX: f32 = 600.0;

    captions
        .iter()
        .enumerate()
        .map(|(i, caption)| {
            let widest = cells
                .iter()
                .filter_map(|row| row.get(i))
                .map(|text| caption_width(text))
                .fold(caption_width(caption), f32::max);
            (widest + PADDING).clamp(MIN, MAX)
        })
        .collect()
}

/// Widths, captions and total for a list, from each column's caption and
/// designed width.
///
/// A saved width wins over the designed one, but never over what the caption
/// needs - a narrower translation must not clip its own header, which is the
/// rule the designed width exists to enforce.
fn sized_columns(
    captions: impl Iterator<Item = (SharedString, f32)>,
    padding: f32,
    saved: &std::collections::HashMap<i64, f32>,
) -> (Vec<f32>, Vec<SharedString>, f32) {
    // Matches the floor the header's drag handle enforces, so a width that
    // came back from the database cannot be narrower than one you can drag to.
    const MIN_COLUMN: f32 = 40.0;

    let (widths, titles): (Vec<f32>, Vec<SharedString>) = captions
        .enumerate()
        .map(|(i, (caption, base))| {
            let width = match saved.get(&(i as i64)) {
                Some(w) => w.max(MIN_COLUMN),
                None => base.max(caption_width(&caption) + padding),
            };
            (width, caption)
        })
        .unzip();
    let total = widths.iter().sum();
    (widths, titles, total)
}

/// Where the torrent list's column order is kept, as comma-separated column ids.
const COLUMN_ORDER_KEY: &str = "ui.torrent_columns";

/// The torrent list's columns as they first appear: the ids in `COLUMNS`
/// order, except Downloaded and Uploaded (16, 17), which came later and sit
/// by the speeds.
const DEFAULT_ORDER: [i32; 19] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 16, 17, 9, 10, 11, 12, 13, 14, 15, 18];

/// The plugins' column, which is in the order only while some plugin has
/// declared one.
const PLUGIN_COLUMN: i32 = 18;

/// The saved column order, made whole: unknown or repeated ids dropped, and
/// any column it does not mention - a newer build's - put after the column it
/// follows in `default`.
fn column_order(saved: Option<&str>, default: &[i32]) -> Vec<i32> {
    let mut order: Vec<i32> = Vec::with_capacity(default.len());
    for id in saved.unwrap_or("").split(',').filter_map(|s| s.trim().parse::<i32>().ok()) {
        if default.contains(&id) && !order.contains(&id) {
            order.push(id);
        }
    }
    for (i, &id) in default.iter().enumerate() {
        if !order.contains(&id) {
            let at = i
                .checked_sub(1)
                .and_then(|p| order.iter().position(|&c| c == default[p]))
                .map_or(if i == 0 { 0 } else { order.len() }, |p| p + 1);
            order.insert(at, id);
        }
    }
    order
}

/// `order` with column `col` moved to position `pos` (clamped).
fn move_column(order: &[i32], col: i32, pos: usize) -> Vec<i32> {
    let mut order = order.to_vec();
    if let Some(from) = order.iter().position(|&c| c == col) {
        order.remove(from);
        order.insert(pos.min(order.len()), col);
    }
    order
}

/// Preferences' colour per torrent state, in the order it lists them, with
/// the `States` ids each one colours (downloading is two states). The last two
/// are not states: `States` keeps the progress bars at 8 and the selection at 9.
const STATE_COLOR_SETTINGS: [(&str, &[usize]); 8] = [
    ("color-downloading", &[3, 4]),
    ("color-seeding", &[6]),
    ("color-completed", &[7]),
    ("color-stopped", &[5]),
    ("color-checking", &[2]),
    ("color-error", &[1]),
    ("color-progress", &[8]),
    ("color-selection", &[9]),
];

/// The colours set for torrent states, indexed by `States` id. Transparent
/// where none is set: those keep the built-in colour of the theme.
fn state_colors(cfg: &crate::core::configuration::Configuration) -> Vec<slint::Color> {
    let mut custom = vec![slint::Color::default(); 10];
    for (name, ids) in STATE_COLOR_SETTINGS {
        let Some((r, g, b)) = crate::cli::find(name)
            .and_then(|s| cfg.get_string(s.key))
            .and_then(|v| crate::cli::parse_color(&v))
        else {
            continue;
        };
        for &i in ids {
            custom[i] = slint::Color::from_rgb_u8(r, g, b);
        }
    }
    custom
}

/// The colour chooser's swatches: 12 hues across, from dark to light down,
/// then a row of greys.
fn color_palette() -> Vec<slint::Color> {
    // HSL to RGB, for s = 1. By hand, not via Slint's from_hsva: that
    // truncates where this rounds, so the darkest red would be #7f0000.
    fn hsl(h: f32, l: f32) -> slint::Color {
        let c = 1.0 - (2.0 * l - 1.0).abs();
        let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
        let (r, g, b) = match (h / 60.0) as u32 {
            0 => (c, x, 0.0),
            1 => (x, c, 0.0),
            2 => (0.0, c, x),
            3 => (0.0, x, c),
            4 => (x, 0.0, c),
            _ => (c, 0.0, x),
        };
        let m = l - c / 2.0;
        let byte = |v: f32| ((v + m) * 255.0).round() as u8;
        slint::Color::from_rgb_u8(byte(r), byte(g), byte(b))
    }
    let mut out = Vec::new();
    for l in [0.25, 0.35, 0.45, 0.55, 0.65, 0.78] {
        out.extend((0..12).map(|i| hsl(i as f32 * 30.0, l)));
    }
    out.extend((0..12).map(|i| {
        let v = (i * 255 / 11) as u8;
        slint::Color::from_rgb_u8(v, v, v)
    }));
    out
}

/// Where column `col`, dragged to `x` along the header, would land: its
/// position once moved (what `move_column` takes), and the edge between two
/// columns as they are laid out now, for the line drawn while dragging.
fn drop_target(widths: &[f32], order: &[i32], col: i32, x: f32) -> (usize, f32) {
    let width = |c: i32| widths.get(c as usize).copied().unwrap_or(0.0);
    let mut left = 0.0;
    let mut pos = 0;
    for &c in order {
        if c != col {
            if x < left + width(c) / 2.0 {
                return (pos, left);
            }
            pos += 1;
        }
        left += width(c);
    }
    (pos, left)
}

/// Show and remember a new column order for the torrent list.
fn set_column_order(window: &MainWindow, ui: &Ui, mut order: Vec<i32>) {
    // Moved while the plugins' column was hidden: the order on screen had no
    // place for it, so it keeps the one it had.
    if !order.contains(&PLUGIN_COLUMN) {
        let saved = column_order(ui.cfg.get_persistent(COLUMN_ORDER_KEY).as_deref(), &DEFAULT_ORDER);
        let at = saved.iter().position(|&c| c == PLUGIN_COLUMN).unwrap_or(order.len());
        order.insert(at.min(order.len()), PLUGIN_COLUMN);
    }
    let text = order.iter().map(i32::to_string).collect::<Vec<_>>().join(",");
    ui.cfg.set_persistent(COLUMN_ORDER_KEY, &text);
    show_column_order(window, order);
}

/// Put an order on screen: without the plugins' column unless a plugin has
/// declared one, and with the total width the scrollbar reads to match.
fn show_column_order(window: &MainWindow, order: Vec<i32>) {
    let shown = crate::plugins::ui::column().is_some();
    let order: Vec<i32> = order.into_iter().filter(|&c| shown || c != PLUGIN_COLUMN).collect();
    let cols = window.global::<Cols>();
    let widths: Vec<f32> = cols.get_w().iter().collect();
    cols.set_total(order.iter().filter_map(|&c| widths.get(c as usize)).sum());
    cols.set_order(ModelRc::new(VecModel::from(order)));
}

/// Push every list's columns into `Cols` and `DCols`.
fn apply_columns(window: &MainWindow, ui: &Rc<Ui>) {
    let d = window.global::<DCols>();
    for (list, name) in RESIZABLE_LISTS.iter().enumerate() {
        let (widths, titles, _) = columns(&ui.tr.borrow(), list, &ui.cfg.get_column_widths(name));
        put_widths(window, list, &widths);
        let titles = ModelRc::new(VecModel::from(titles));
        match list {
            0 => window.global::<Cols>().set_titles(titles),
            1 => d.set_files_titles(titles),
            2 => d.set_peers_titles(titles),
            _ => d.set_trackers_titles(titles),
        }
    }
    // After the widths, which the order's total is summed from.
    show_column_order(window, column_order(ui.cfg.get_persistent(COLUMN_ORDER_KEY).as_deref(), &DEFAULT_ORDER));
    // The language may have changed the generic caption; the plugin's own
    // is put back on the next tick.
    *ui.plugin_column.borrow_mut() = None;
}

/// Show, hide and caption the plugins' column to match what plugins have
/// declared, and hand back each torrent's text in it.
///
/// Cheap when nothing changed, which is every tick but the one after a plugin
/// declares or drops its column: the caption is compared with the one last
/// shown before anything is written.
fn sync_plugin_column(window: &MainWindow, ui: &Rc<Ui>) -> std::collections::BTreeMap<String, String> {
    let (caption, values) = match crate::plugins::ui::column() {
        Some((title, values)) => (Some(title.unwrap_or_else(|| ui.tr.borrow().i18n("plugins"))), values),
        None => (None, Default::default()),
    };
    if ui.plugin_column.borrow().as_ref() != Some(&caption) {
        let cols = window.global::<Cols>();
        if let Some(text) = &caption {
            let titles: Vec<SharedString> = cols
                .get_titles()
                .iter()
                .enumerate()
                .map(|(i, t)| if i as i32 == PLUGIN_COLUMN { SharedString::from(text.as_str()) } else { t })
                .collect();
            cols.set_titles(ModelRc::new(VecModel::from(titles)));
        }
        show_column_order(window, column_order(ui.cfg.get_persistent(COLUMN_ORDER_KEY).as_deref(), &DEFAULT_ORDER));
        *ui.plugin_column.borrow_mut() = Some(caption);
    }
    values
}

/// The strings each list is currently showing, one Vec per row.
///
/// Read back out of the Slint models rather than from the session: what a
/// column has to fit is what is drawn in it, and these are already the
/// formatted values.
fn visible_cells(window: &MainWindow, list: usize) -> Vec<Vec<String>> {
    fn collect<T: 'static>(m: ModelRc<T>, f: impl Fn(&T) -> Vec<String>) -> Vec<Vec<String>> {
        m.iter().map(|row| f(&row)).collect()
    }
    match list {
        0 => collect(window.get_rows(), |r| {
            vec![
                r.name.to_string(),
                r.queue.to_string(),
                r.size.to_string(),
                r.remaining.to_string(),
                r.status.to_string(),
                String::from("100 %"),
                r.eta.to_string(),
                r.dl.to_string(),
                r.ul.to_string(),
                r.availability.to_string(),
                r.ratio.to_string(),
                r.seeds.to_string(),
                r.peers.to_string(),
                r.added.to_string(),
                r.completed.to_string(),
                r.label.to_string(),
                r.downloaded.to_string(),
                r.uploaded.to_string(),
                r.plugin.to_string(),
            ]
        }),
        1 => collect(window.get_detail_files(), |f| {
            vec![
                // The tree indent is part of what the name column has to fit.
                " ".repeat((f.depth.max(0) as usize) * 3) + f.name.as_str(),
                f.size.to_string(),
                String::from("100 %"),
                String::from("Yes"),
            ]
        }),
        2 => collect(window.get_detail_peers(), |p| {
            vec![
                p.addr.to_string(),
                // The flag sits in this column too - 28px of it.
                format!("     {}", p.country),
                p.status.to_string(),
                p.downloaded.to_string(),
                p.pieces.to_string(),
                p.client.to_string(),
                p.connection.to_string(),
                p.progress.to_string(),
                p.uploaded.to_string(),
            ]
        }),
        3 => collect(window.get_detail_trackers(), |t| {
            vec![
                if t.indented { format!("   {}", t.url) } else { t.url.to_string() },
                t.status.to_string(),
                t.seeds.to_string(),
                t.leeches.to_string(),
                t.fails.to_string(),
                t.next_announce.to_string(),
            ]
        }),
        _ => Vec::new(),
    }
}

/// Captions, for measuring - the header has to fit as well as the cells.
fn current_titles(window: &MainWindow, list: usize) -> Vec<SharedString> {
    let d = window.global::<DCols>();
    let model = match list {
        0 => window.global::<Cols>().get_titles(),
        1 => d.get_files_titles(),
        2 => d.get_peers_titles(),
        3 => d.get_trackers_titles(),
        _ => return Vec::new(),
    };
    model.iter().collect()
}

/// Write widths back, keeping the total the scrollbars read in step.
fn put_widths(window: &MainWindow, list: usize, widths: &[f32]) {
    let total: f32 = widths.iter().sum();
    let model = ModelRc::new(VecModel::from(widths.to_vec()));
    let d = window.global::<DCols>();
    match list {
        0 => {
            // Only the columns on screen: the plugins' column keeps a width
            // while it is hidden, and counting it would leave blank room.
            let c = window.global::<Cols>();
            let shown: f32 = c.get_order().iter().filter_map(|i| widths.get(i as usize)).sum();
            c.set_w(model);
            c.set_total(shown);
        }
        1 => {
            d.set_files(model);
            d.set_files_total(total);
        }
        2 => {
            d.set_peers(model);
            d.set_peers_total(total);
        }
        3 => {
            d.set_trackers(model);
            d.set_trackers_total(total);
        }
        _ => {}
    }
}

/// Remember a whole list's widths, so a reset or an auto-fit survives a
/// restart the same way a hand drag does.
fn save_widths(ui: &Rc<Ui>, list: usize, widths: &[f32]) {
    let Some(name) = RESIZABLE_LISTS.get(list) else {
        return;
    };
    for (i, w) in widths.iter().enumerate() {
        ui.cfg.set_column_width(name, i as i64, *w);
    }
}

/// Put the Overview's divider where the right-hand column stops needing room.
///
/// The right column is the one with a hard requirement: it carries the info
/// hashes, and a v2 hash is 64 hex characters that mean nothing truncated. So
/// it gets exactly the width its widest row needs and the LEFT column takes
/// whatever is left over - the left side holds the name and the save path,
/// which elide without losing the point.
///
/// Measured from the values on screen rather than from a constant, because
/// the labels are translated: "Info hash (v2)" is longer in some languages
/// than others, and a fixed number would clip the caption in those.
fn fit_overview(window: &MainWindow) {
    // Field's label column, plus its spacing and the cell padding either side.
    const LABEL: f32 = 110.0;
    const CHROME: f32 = 8.0 + 12.0;

    let widest = |label: &SharedString, value: &SharedString| {
        caption_width(label.as_str()).max(LABEL) + CHROME + caption_width(value.as_str())
    };

    // Every pair drawn on the right, the hashes included - whichever of them
    // is showing.
    let need = [
        widest(&window.get_d_hash_label(), &window.get_d_hash()),
        widest(&window.get_d_hash2_label(), &window.get_d_hash2()),
        widest(&SharedString::from(""), &window.get_d_status()),
        widest(&SharedString::from(""), &window.get_d_uploaded()),
        widest(&SharedString::from(""), &window.get_d_peers()),
        widest(&SharedString::from(""), &window.get_d_completed()),
    ]
    .into_iter()
    .fold(0.0f32, f32::max);

    // In LOGICAL pixels, which is what layouts speak in: `size()` is physical,
    // twice every width here on a 200% display. Minus what the scrollbar takes.
    let handle = window.window();
    let available = handle.size().to_logical(handle.scale_factor()).width - 24.0;
    // The left column keeps a floor of its own: handing the whole panel to the
    // right side would leave the name and save path unreadable, which is worse
    // than eliding a hash the context menu can widen again.
    let split = (available - need).clamp(200.0, (available - 220.0).max(200.0));
    window.set_details_split(split);
}

/// One list's column captions and widths.
///
/// Each column is the wider of its designed width and what its caption needs,
/// so switching language cannot clip a header. Returns the widths, the
/// captions and their total.
fn columns(tr: &Translator, list: usize, saved: &std::collections::HashMap<i64, f32>)
-> (Vec<f32>, Vec<SharedString>, f32) {
    let captions = COLUMNS[list].iter().map(|&(key, base)| {
        let caption = if key == "#" { key.into() } else { ui_string(tr, key) };
        (caption, base)
    });
    // 12px of cell padding. The torrent list adds room for the "  ^" sort
    // arrow the caption grows by when the column is the active sort; the
    // detail lists do not sort.
    sized_columns(captions, if list == 0 { 12.0 + 18.0 } else { 12.0 }, saved)
}

/// Wire the translation lookup on a top-level component.
///
/// Slint globals are per top-level component, not per process: the main
/// window, every dialog and the tray icon each get their own copy of `L`, and
/// an unwired one returns "" for every lookup. That has now bitten twice - a
/// Preferences window with no title, and a tray menu whose two items were
/// blank, which looked like a theming fault rather than empty strings.
/// Everything that owns an `L` goes through here.
fn wire_translations<T>(component: &T, ui: &Rc<Ui>)
where
    T: slint::ComponentHandle,
    for<'a> L<'a>: slint::Global<'a, T>,
{
    let u = ui.clone();
    component
        .global::<L>()
        .on_s(move |_revision, key| ui_string(&u.tr.borrow(), key.as_str()));
}

type ClipResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync + 'static>>;

#[cfg(all(unix, not(target_os = "macos")))]
thread_local! {
    /// The Wayland clipboard, made once from the main window's connection and
    /// kept: Wayland only tells a client what is on the clipboard while it is
    /// listening, and a copy is served from here for as long as it lives.
    ///
    /// Leaked rather than owned: dropping it at exit would wind down its
    /// worker against a display the backend may already have closed.
    static WAYLAND_CLIPBOARD: RefCell<Option<&'static mut copypasta::wayland_clipboard::Clipboard>> =
        const { RefCell::new(None) };
}

thread_local! {
    /// The clipboard everywhere else, also made once and kept. On X11 a copy
    /// is not handed to the server: the program that copied serves it to
    /// whoever pastes, for as long as it holds the selection. A context made
    /// per call took that ownership with it when it was dropped at the end of
    /// the copy, so Copy magnet / Copy hash put nothing on the clipboard - on
    /// an X11 session, an AppImage run there, and XWayland - unless a
    /// clipboard manager happened to rescue it. Someone else copying still
    /// takes the selection over; holding it only means ours survives until
    /// then. Windows and macOS keep the data themselves, so there it costs
    /// nothing either way.
    static SYSTEM_CLIPBOARD: RefCell<Option<copypasta::ClipboardContext>> = const { RefCell::new(None) };
}

/// Run `f` against the system clipboard.
///
/// On Wayland it is read natively. The X11 one is not a fallback there: KWin
/// only brings the X11 clipboard up to date while an X11 window has focus, so
/// a native Wayland window reading it got a stale copy - a magnet link copied
/// in the browser never reached the Add magnet box.
///
/// `window` is any window of ours that is up: its Wayland connection is the
/// one the clipboard listens on, and the window that is up is not always the
/// main one - Add magnet can be opened from the tray with the main window
/// hidden, and then the dialog is the only window there is.
///
/// Elsewhere, one context for the life of the process - see
/// [`SYSTEM_CLIPBOARD`].
fn with_clipboard<R>(
    window: &slint::Window,
    f: impl FnOnce(&mut dyn copypasta::ClipboardProvider) -> ClipResult<R>,
) -> ClipResult<R> {
    if let Some(mut clip) = test_clipboard() {
        return f(&mut clip);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // Made once, from whichever window is up first, then used whatever
        // window is asking: every window shares the one connection.
        if WAYLAND_CLIPBOARD.with_borrow(Option::is_none) {
            match display_of(window) {
                Display::Wayland(display) => WAYLAND_CLIPBOARD.with_borrow_mut(|clip| {
                    // SAFETY: the window's wl_display is the backend's one
                    // connection, shared by every window and open until the
                    // process exits.
                    *clip = Some(Box::leak(Box::new(unsafe {
                        copypasta::wayland_clipboard::create_clipboards_from_external(display).1
                    })));
                }),
                // Not the X11 clipboard instead: on a Wayland session that is
                // XWayland's copy, which can be an old one - and an old magnet
                // link in the Add magnet box is worse than an empty box.
                // Add magnet asks again a moment later.
                Display::NotYet => return Err("the window is not up yet".into()),
                Display::Other => {}
            }
        }
        if WAYLAND_CLIPBOARD.with_borrow(Option::is_some) {
            return WAYLAND_CLIPBOARD.with_borrow_mut(|clip| f(&mut **clip.as_mut().unwrap()));
        }
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    let _ = window;
    SYSTEM_CLIPBOARD.with_borrow_mut(|clip| {
        let clip = match clip {
            Some(clip) => clip,
            None => clip.insert(copypasta::ClipboardContext::new()?),
        };
        f(clip)
    })
}

/// The clipboard tests use: a test run must neither read the developer's
/// clipboard (Add magnet does, to pre-fill links) nor overwrite it (Copy hash).
/// Shared by every test thread, like the real one.
#[cfg(test)]
pub(crate) static CLIPBOARD: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

#[cfg(test)]
struct TestClipboard;

#[cfg(test)]
impl copypasta::ClipboardProvider for TestClipboard {
    fn get_contents(&mut self) -> ClipResult<String> {
        Ok(CLIPBOARD.lock().unwrap().clone())
    }
    fn set_contents(&mut self, text: String) -> ClipResult<()> {
        *CLIPBOARD.lock().unwrap() = text;
        Ok(())
    }
}

#[cfg(test)]
thread_local! {
    /// Set by the tests that are about the desktop's own clipboard - run on a
    /// display of their own, never the developer's - to get the real one.
    pub(crate) static REAL_CLIPBOARD: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
fn test_clipboard() -> Option<TestClipboard> {
    (!REAL_CLIPBOARD.get()).then_some(TestClipboard)
}

#[cfg(not(test))]
fn test_clipboard() -> Option<copypasta::nop_clipboard::NopClipboardContext> {
    None
}

/// What kind of display a window is on.
#[cfg(all(unix, not(target_os = "macos")))]
enum Display {
    /// Wayland, and its wl_display.
    Wayland(*mut std::ffi::c_void),
    /// X11, or anything else that is not Wayland.
    Other,
    /// No answer yet: the window has not been made on the display.
    NotYet,
}

#[cfg(all(unix, not(target_os = "macos")))]
fn display_of(window: &slint::Window) -> Display {
    use raw_window_handle::{HasDisplayHandle, RawDisplayHandle};

    let handle = window.window_handle();
    match handle.display_handle().map(|h| h.as_raw()) {
        Ok(RawDisplayHandle::Wayland(wayland)) => Display::Wayland(wayland.display.as_ptr()),
        Ok(_) => Display::Other,
        Err(_) => Display::NotYet,
    }
}

/// Put text on the system clipboard.
fn copy_to_clipboard(window: &MainWindow, ui: &Rc<Ui>, text: String) {
    let result = with_clipboard(window.window(), |clip| clip.set_contents(text));
    match result {
        // Confirming here rather than at each call site: the clipboard gives
        // no visible feedback of its own, so a copy that says nothing looks
        // like a menu item that did nothing.
        Ok(()) => toast(window, &ui.tr.borrow().i18n("copied_to_clipboard"), false),
        Err(err) => tracing::error!("cannot write to the clipboard: {err}"),
    }
}

/// Block or unblock the main window, if that is not already its state.
fn set_modal(ui: &Rc<Ui>, blocked: bool) {
    if ui.blocked.replace(blocked) == blocked {
        return;
    }
    if let Some(window) = ui.main.borrow().as_ref().and_then(|w| w.upgrade()) {
        modal::set_blocked(&window, blocked);
    }
}

/// Show a dialog and keep it: close handling and translations wired, its
/// height clamped to the screen, and stored in its slot, which is what keeps
/// it alive while it is open - `dialog_visible` drops it once it is not.
fn present<T>(ui: &Rc<Ui>, slot: &RefCell<Option<T>>, dialog: T)
where
    T: slint::ComponentHandle + 'static,
    for<'a> L<'a>: slint::Global<'a, T>,
    for<'a> Screen<'a>: slint::Global<'a, T>,
    for<'a> AppTheme<'a>: slint::Global<'a, T>,
{
    // Globals are per top-level component, not per process: every dialog gets
    // its own copy of L, and an unwired one returns "" - which showed up as a
    // Preferences window with no title at all.
    wire_translations(&dialog, ui);

    // The dialog's own X button unblocks the main window before it hides.
    // That path never reaches `dismiss`, so without this the title-bar close
    // still flickered another application to the front while the Cancel
    // button no longer did.
    let u = ui.clone();
    dialog.window().on_close_requested(move || {
        set_modal(&u, false);
        slint::CloseRequestResponse::HideWindow
    });

    let _ = dialog.show();
    modal::theme_title_bar(&dialog, &theme_id(&ui.cfg));
    clamp_to_screen(&dialog);
    *slot.borrow_mut() = Some(dialog);
}

/// The theme setting: "system", "light" or "dark".
fn theme_id(cfg: &crate::core::configuration::Configuration) -> String {
    cfg.get_string("theme_id").unwrap_or_else(|| String::from("system"))
}

/// Whether every one of `selected` carries the tag - which is what its tick in
/// the context menu shows. Nothing selected is "no": one click then tags them
/// all, which is the useful direction.
fn all_tagged(cfg: &crate::core::configuration::Configuration, selected: &[String], tag_id: i32) -> bool {
    !selected.is_empty()
        && selected
            .iter()
            .all(|hash| cfg.tags_for(hash).iter().any(|t| t.id == tag_id))
}

/// A remembered length - a splitter, a column - if it is still one that fits.
/// A stored value outside `range` is ignored rather than trusted: one that no
/// longer fits the window would leave nothing to grab.
fn saved_len(
    cfg: &crate::core::configuration::Configuration,
    key: &str,
    range: std::ops::RangeInclusive<f32>,
) -> Option<f32> {
    cfg.get_persistent(key)
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|v| v.is_finite() && range.contains(v))
}

/// A handler that only closes `dialog` - Cancel, Close, and the like.
fn closer<T: slint::ComponentHandle + 'static>(dialog: &T, ui: &Rc<Ui>) -> impl Fn() + 'static {
    let (weak, u) = (dialog.as_weak(), ui.clone());
    move || {
        if let Some(d) = weak.upgrade() {
            dismiss(&u, &d);
        }
    }
}

/// Dismiss a dialog.
///
/// The unblock MUST happen before the hide. Windows will not activate a
/// disabled window, so a dialog destroyed while its owner is still disabled
/// makes the shell hand the foreground to whatever is next in the Z-order -
/// usually another application. Re-enabling afterwards and grabbing the
/// foreground back worked, but the other window was visible in between.
fn dismiss<T: slint::ComponentHandle>(ui: &Rc<Ui>, dialog: &T) {
    set_modal(ui, false);
    let _ = dialog.hide();
}

/// Is this dialog on screen? `Option::None` covers "never opened".
///
/// Claims ownership of it while it is, which is what makes closing it hand
/// activation back to the main window - and drops it once it is not, which is
/// what makes closing it mean closed.
///
/// Dialogs used to be hidden and kept, so the second open re-showed the same
/// window. That skipped the shell's open animation, so a reopened dialog
/// appeared instantly where a new one fades in, and it carried whatever state
/// the last open had left in it. Dropping it here rather than at each close
/// site covers every route out of a dialog - Ok, Cancel, Escape, the X - with
/// one rule, and the 100ms tick this runs on lands well after the close
/// animation has started, so nothing is cut short.
fn dialog_visible<T>(slot: &RefCell<Option<T>>, owner: &MainWindow) -> bool
where
    T: slint::ComponentHandle,
    for<'a> Repaint<'a>: slint::Global<'a, T>,
{
    {
        let borrowed = slot.borrow();
        let Some(dialog) = borrowed.as_ref() else {
            return false;
        };
        // A minimised dialog is still visible in this sense - see
        // `poll_minimize_to_tray`, which relies on the same thing - so this
        // does not destroy a window the user only put away for a moment.
        if dialog.window().is_visible() {
            modal::own(dialog, owner);
            // Moved to a screen with another scaling: repaint all of it - see
            // Repaint in globals.slint.
            let repaint = dialog.global::<Repaint>();
            let scale = dialog.window().scale_factor();
            if repaint.get_scale() != scale {
                repaint.set_scale(scale);
                repaint.set_flip(!repaint.get_flip());
            }
            return true;
        }
    }
    // Taken out before dropping: destroying the component can run code that
    // reaches back into this slot, and it must not still be borrowed then.
    let closed = slot.borrow_mut().take();
    drop(closed);
    false
}

/// Run `$body` once per dialog slot on `Ui`, with `$slot` bound to it.
///
/// A macro because every slot holds a different component type. The one list
/// of them: a dialog missing from a hand-kept copy was never redrawn on a
/// language change.
macro_rules! for_each_dialog {
    ($ui:ident, |$slot:ident| $body:expr) => {
        for_each_dialog!(@ $ui, $slot, $body; magnet_dialog, prefs_dialog, about_dialog,
            cli_help_dialog, update_dialog, create_dialog, torrent_dialog, close_prompt,
            db_prompt, remove_dialog, rename_dialog, rename_prompt, restart_prompt, pico_dialog,
            migrate_dialog)
    };
    (@ $ui:ident, $slot:ident, $body:expr; $($field:ident),*) => {
        $({
            let $slot = &$ui.$field;
            $body;
        })*
    };
}

/// True while any dialog is up, which is when the main window is blocked.
///
/// Every slot is checked rather than short-circuiting on the first hit: the
/// ownership side effect above has to reach all of them.
fn any_dialog_open(ui: &Rc<Ui>, owner: &MainWindow) -> bool {
    let mut open = false;
    for_each_dialog!(ui, |slot| open |= dialog_visible(slot, owner));
    open
}

/// What closing the main window means: quit, hide into the tray, or ask.
///
/// The window's X, File > Exit and (when there is no tray to hide into)
/// everything else all come through here, so the three cannot drift apart -
/// which they had, with File > Exit quitting outright while X asked.
///
/// Returns what to do with the window, so `on_close_requested` can return it
/// directly and the menu path can act on it.
fn request_close(window: &MainWindow, ui: &Rc<Ui>) -> slint::CloseRequestResponse {
    if !ui.cfg.get_bool("show_in_notification_area") {
        // Nothing to hide into, so closing has to mean exit whatever the
        // saved preference says.
        let _ = slint::quit_event_loop();
        return slint::CloseRequestResponse::HideWindow;
    }
    // Only "exit" quits outright and only "minimize" hides silently; anything
    // else - including no saved preference at all - asks.
    match ui
        .cfg
        .get_persistent("ui.close_action")
        .unwrap_or_default()
        .as_str()
    {
        "exit" => {
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        }
        "minimize" => slint::CloseRequestResponse::HideWindow,
        _ => {
            ask_on_close(window, ui);
            slint::CloseRequestResponse::KeepWindowShown
        }
    }
}

/// Bring the window back from the tray. Port of `restore_from_tray`.
fn restore(window: &MainWindow) {
    if let Err(err) = window.show() {
        tracing::error!("cannot show the window: {err}");
        return;
    }
    gpu_trial_shown();
    window.window().set_minimized(false);
    // The first show of a window started in the tray: no title bar to theme
    // before now.
    modal::theme_title_bar(window, &window.get_theme_id());
    // slint::Window has no raise or focus call, so this goes to the platform.
    modal::raise(window);
}

/// `.torrent` files dropped on the window (issue #49) go where double-clicked
/// ones do, through [`handle_params`]: the Add dialog, unless Preferences skips
/// it. Anything else dropped is ignored there.
///
/// Slint has no drop event of its own; winit's is used underneath. winit sends
/// one event per file, all in the same turn of the event loop, so they are
/// gathered and handed over together a moment later - one Add dialog for five
/// files, not five dialogs in a row.
///
/// ponytail: winit 0.30 reports drops on Windows, macOS and X11, not Wayland,
/// so on a Wayland session nothing arrives here. Revisit with winit 0.31.
fn accept_dropped_files(window: &MainWindow, ui: &Rc<Ui>) {
    use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
    let dropped: Rc<RefCell<Vec<String>>> = Rc::default();
    let ui = ui.clone();
    window.window().on_winit_window_event(move |window, event| {
        // Here because a window has one filter; see listen_to_clipboard.
        listen_to_clipboard(window);
        if let WindowEvent::DroppedFile(path) = event {
            if dropped.borrow().is_empty() {
                let (dropped, ui) = (dropped.clone(), ui.clone());
                slint::Timer::single_shot(std::time::Duration::ZERO, move || {
                    let paths = std::mem::take(&mut *dropped.borrow_mut());
                    handle_params(&ui, &paths);
                });
            }
            dropped.borrow_mut().push(path.to_string_lossy().into_owned());
        }
        EventResult::Propagate
    });
}

/// Handle `.torrent` paths and `magnet:` links from argv, or forwarded by a
/// second instance.
///
/// Both kinds go through the Add dialog, so the save path and the file
/// selection can be set before anything is written - unless Preferences says
/// to skip it.
fn handle_params(ui: &Rc<Ui>, args: &[String]) {
    let mut magnets = Vec::new();
    for arg in args {
        if arg.starts_with("magnet:") {
            magnets.push(arg.clone());
        } else if arg.to_lowercase().ends_with(".torrent") {
            match std::fs::read(arg) {
                Ok(bytes) => ui.pending.borrow_mut().push(AddTorrentSource::TorrentFileBytes(bytes)),
                // Not fatal: one unreadable path should not stop the others.
                Err(err) => tracing::error!("cannot read {arg}: {err}"),
            }
        }
    }
    add_magnets(ui, magnets);
    show_next_pending(ui);
}

/// Add magnet links, through the Add dialog unless Preferences says to skip it.
///
/// The dialog opens at once, the way qBittorrent's does. It used to wait for
/// the swarm to hand over the metadata first - up to a minute and a half with
/// only a toast to show for it - and a magnet nobody answered for never got a
/// dialog at all. Now the metadata is fetched while the dialog is up: if it
/// arrives, the file list fills in; if it has not by the time Add is pressed,
/// the magnet goes in anyway and shows as "Downloading metadata" in the list
/// until it does.
fn add_magnets(ui: &Rc<Ui>, links: Vec<String>) {
    if links.is_empty() {
        return;
    }

    if ui.cfg.get_bool("skip_add_torrent_dialog") {
        for magnet in links {
            ui.session.add_torrent(
                AddTorrentSource::MagnetUri(magnet),
                AddParams { start_torrent: true, ..Default::default() },
            );
        }
        return;
    }

    ui.pending
        .borrow_mut()
        .extend(links.into_iter().map(AddTorrentSource::MagnetUri));
}

/// Deliver magnet metadata to the Add dialog row it was fetched for. Called
/// from the refresh tick.
///
/// Also where a dialog closed with its X lets go of its fetches: the close
/// drops the window but not the batch, which is held here too.
fn poll_magnets(ui: &Rc<Ui>) {
    if ui.torrent_dialog.borrow().is_none() {
        // Dropping the batch aborts whatever it was still fetching.
        ui.add_batch.borrow_mut().take();
    }

    let outcomes = match ui.magnet_slot.lock() {
        Ok(mut slot) if !slot.is_empty() => std::mem::take(&mut *slot),
        _ => Vec::new(),
    };
    let batch = ui.add_batch.borrow().clone();
    if let Some(batch) = batch {
        for outcome in outcomes {
            batch.metadata_arrived(ui, outcome);
        }
    }

    show_next_pending(ui);
}

/// Pull the session's current state into the model.
fn refresh(window: &MainWindow, ui: &Rc<Ui>, model: &Rc<VecModel<Row>>) {
    drain_notifications(window, ui);

    // Read rather than remembered: the schedule turns these on by itself, and
    // the toolbar button has to show what is actually in force.
    window.set_alt_speed_on(crate::bittorrent::limits::alt_speed_active(
        &ui.cfg,
        chrono::Local::now(),
    ));

    // The web interface can change the language too, and it writes the setting
    // rather than calling in here. This costs one string compare a second and
    // returns immediately when nothing changed - `apply_language` is a no-op
    // unless the stored locale differs from the one on screen.
    apply_language(window, ui);

    let mut rows = ui.session.torrents(&ui.labels());

    // Counted here, before the filters below narrow `rows`: the tray reports
    // what the application is doing, not what the current view happens to
    // show. Queued, paused and checking torrents are none of these - the
    // tooltip says "actively", so it means transferring.
    let (n_downloading, n_seeding) =
        rows.iter()
            .fold((0usize, 0usize), |(down, seed), r| match r.state {
                State::Downloading | State::DownloadingMetadata => (down + 1, seed),
                State::Uploading => (down, seed + 1),
                _ => (down, seed),
            });

    // Queue limits, before any filtering: the scheduler decides what runs
    // across the whole session, not across whatever the current filter shows.
    //
    // Called here because this is the only periodic tick that already has the
    // rows. Session::enforce_queue existed and was never called from anywhere,
    // so "Active limit", "Active downloads" and "Active seeds" were stored by
    // Preferences and acted on by nothing.
    //
    // A headless run has no window and so no such tick; `run_headless` in
    // main.rs makes this same call on a timer of its own.
    ui.session.enforce_queue(
        &rows,
        ui.cfg.get_int("libtorrent.active_limit").unwrap_or(0),
        ui.cfg.get_int("libtorrent.active_downloads").unwrap_or(0),
        ui.cfg.get_int("libtorrent.active_seeds").unwrap_or(0),
    );

    // Filters first, then the sort. Both happen before anything indexes into
    // rows: selection and the context menu map a row index to a torrent, so
    // they must see exactly what the list shows.
    if let Some(filter) = ui.active_filter.borrow().as_ref() {
        rows.retain(|r| filter.includes(r));
    }
    if let Some(filter) = ui.console_filter.borrow().as_ref() {
        rows.retain(|r| filter.includes(r));
    }
    if let Some(label_id) = *ui.active_label.borrow() {
        rows.retain(|r| r.label_id == Some(label_id));
    }

    let plugin_column = sync_plugin_column(window, ui);
    if let Some((column, ascending)) = ui.sort.get() {
        sort_rows(&mut rows, column, ascending);
        // The plugins' column holds nothing the session knows, so it sorts
        // here, by its text, with the name still breaking ties.
        if column == PLUGIN_COLUMN as usize {
            let text = |h: &str| plugin_column.get(h).map(|t| t.to_lowercase()).unwrap_or_default();
            rows.sort_by(|a, b| {
                let ord = text(&a.info_hash).cmp(&text(&b.info_hash));
                if ascending { ord } else { ord.reverse() }
            });
        }
    }

    // Drop selections for torrents that are gone, or the count in the status
    // bar drifts upwards every time one is removed.
    {
        let live: HashSet<&str> = rows.iter().map(|r| r.info_hash.as_str()).collect();
        ui.selected
            .borrow_mut()
            .retain(|h| live.contains(h.as_str()));
    }

    // Read each tick rather than pushed on save: Preferences, `--set` and the
    // web interface all change it, and this is the one place all three reach.
    window.set_state_colors(ui.cfg.get_bool("ui.state_colors"));
    let states = window.global::<States>();
    states.set_custom(ModelRc::new(VecModel::from(state_colors(&ui.cfg))));
    states.set_outline(ui.cfg.get_bool("ui.selected_text_outline"));
    states.set_shadow(ui.cfg.get_bool("ui.selected_text_shadow"));

    let selected = ui.selected.borrow().clone();
    let mapped: Vec<Row> = rows
        .iter()
        .map(|r| {
            let mut row = to_row(r, &ui.tr.borrow(), selected.contains(&r.info_hash));
            if let Some(text) = plugin_column.get(&r.info_hash) {
                row.plugin = text.as_str().into();
            }
            row
        })
        .collect();

    // The rest of what plugins put in the main window: their items on the
    // torrent menu, their status-bar text, and whether the details panel
    // has a Plugins tab. Each compared before it is written.
    let torrent_menu = menu_rows(crate::plugins::ui::torrent_menu_items());
    if list_changed(&window.get_torrent_menu_items(), &torrent_menu) {
        window.set_torrent_menu_items(ModelRc::new(VecModel::from(torrent_menu)));
    }
    let status = crate::plugins::ui::status_bar_text();
    if window.get_plugin_status() != status.as_str() {
        window.set_plugin_status(status.into());
    }
    let searchable = !crate::plugins::search::engines().is_empty();
    if window.get_search_available() != searchable {
        window.set_search_available(searchable);
    }
    let details_shown = !crate::plugins::ui::details_sections("").is_empty();
    if window.get_plugin_details_shown() != details_shown {
        window.set_plugin_details_shown(details_shown);
        // The tab went away under whoever was looking at it.
        if !details_shown && window.get_current_tab() == 4 {
            window.set_current_tab(0);
        }
    }

    // Write only the rows that actually differ.
    //
    // `set_vec` replaces the model, which Slint takes as "every row changed":
    // it re-lays-out and repaints the whole list, once a second, whether or
    // not anything moved. On a HiDPI screen that is several million pixels of
    // rasterising per tick, and it measured at roughly a third of a core with
    // the window merely open and idle.
    //
    // Per-row writes notify per row, so a list where nothing changed - every
    // torrent paused, or simply a second in which no rate text moved - costs
    // no repaint at all. The generated row struct derives `PartialEq`, which
    // is what makes the comparison a one-liner.
    //
    // The length check first: a row added or removed shifts every index after
    // it, so there is nothing to diff against and replacing is both correct
    // and cheaper than reconciling.
    if model.row_count() == mapped.len() {
        for (index, row) in mapped.into_iter().enumerate() {
            if model.row_data(index).as_ref() != Some(&row) {
                model.set_row_data(index, row);
            }
        }
    } else {
        model.set_vec(mapped);
    }

    let (down, up) = ui.session.session_rates();
    // Two readings rather than one string: each sits beside its own arrow in
    // the status bar, and the glyph says which is which.
    window.set_rate_down(utils::to_human_speed(down).as_str().into());
    window.set_rate_up(utils::to_human_speed(up).as_str().into());

    // Preferences > "Show speed in title bar" - what the taskbar shows while
    // the window is behind something else. Written only on a change.
    let title = if ui.cfg.get_bool("ui.speed_in_title") {
        let speeds = ui.tr.borrow().i18n_args(
            "title_speeds",
            &[&utils::to_human_speed(down), &utils::to_human_speed(up)],
        );
        format!("{speeds} {}", window_title())
    } else {
        window_title()
    };
    if window.get_window_title() != title.as_str() {
        window.set_window_title(title.into());
    }

    // Reachability, from the only evidence available without asking a stranger
    // on the internet: whether a peer out there has connected IN to us.
    // `crate::bittorrent::mse` counts those on the accept path.
    //
    // Three states, and the middle one is the honest one - a port with no
    // inbound traffic yet might be firewalled or might just be five seconds
    // old, and nothing here can tell those apart.
    {
        let listening = ui.session.listen_port();
        let inbound = crate::bittorrent::mse::inbound_from_internet();
        let (state, key) = match (listening, inbound) {
            (None, _) => (0, "port_closed"),
            (Some(_), 0) => (1, "port_waiting"),
            (Some(_), _) => (2, "port_open"),
        };

        let tr = ui.tr.borrow();
        let tip = match listening {
            Some(port) => format!("{}: {}\n{}", tr.i18n("port"), port, tr.i18n(key)),
            None => tr.i18n(key),
        };
        drop(tr);

        window.set_port_state(state);
        window.set_port_tip(tip.as_str().into());
    }

    // The two privacy indicators, read from the settings rather than from the
    // session: they say what this client was TOLD to do. Whether the proxy is
    // actually reachable is a different question, and one the transfer rates
    // answer better than an icon could.
    {
        let tr = ui.tr.borrow();

        let proxy = crate::core::http::proxy_url(&ui.cfg);
        window.set_proxy_active(proxy.is_some());
        if let Some(url) = proxy {
            // The host and port, never the credentials - a status bar tooltip
            // is not a place to put a password.
            let shown = url
                .rsplit('@')
                .next()
                .unwrap_or("")
                .trim_start_matches("socks5h://")
                .to_owned();
            window.set_proxy_tip(format!("{}: {shown}", tr.i18n("proxy")).as_str().into());
        }

        let bound = ui
            .cfg
            .get_string("network.bind_interface")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        // Browsers watching through the web interface. Read every tick rather
        // than pushed: the web server is rebuilt whenever its settings change,
        // and a push would have to survive that.
        let clients = crate::webui::connected_clients();
        window.set_web_clients(clients as i32);
        if clients > 0 {
            window.set_web_clients_tip(
                format!("{}: {clients}", tr.i18n("web_clients"))
                    .as_str()
                    .into(),
            );
        }

        window.set_bound_active(bound.is_some());
        if let Some(name) = bound {
            // The watchdog runs from here because this is the only periodic
            // tick there is; it only looks anything up when strict mode and a
            // binding are both set, so an ordinary session pays nothing.
            let intact = ui.session.watch_binding(&ui.cfg);
            window.set_bound_lost(!intact);
            let label = if intact { "bound_interface" } else { "bound_interface_lost" };
            window.set_bound_tip(format!("{}: {name}", tr.i18n(label)).as_str().into());
        }
    }

    // The toolbar chart, from the same reading rather than a second one: two
    // calls a second apart would put the label and the chart slightly out of
    // step, which is visible when a torrent starts.
    {
        let mut history = ui.rates.borrow_mut();
        if history.len() == SPARK_SAMPLES {
            history.pop_front();
        }
        history.push_back((down, up));

        let downs: Vec<i64> = history.iter().map(|(d, _)| *d).collect();
        let ups: Vec<i64> = history.iter().map(|(_, u)| *u).collect();

        // A peak each, not one shared between them. The charts are separate
        // widgets now, so each fills its own height at its own busiest moment.
        // Sharing a scale would flatten upload - usually a fraction of download
        // on a torrent client - into a line along the bottom saying nothing.
        // The cost is that the two cannot be compared by height, which is what
        // the peak in each tooltip is for.
        let series: [(&[i64], &str, i64); 2] =
            [(&downs, "DL", down), (&ups, "UL", up)];
        for (values, label, now) in series {
            let peak = values.iter().copied().max().unwrap_or(0);
            let path: slint::SharedString = spark_path(values, peak).as_str().into();
            // Without the peak a full-height line means nothing: it is always
            // full height at the peak, whether that is 2 MB/s or 2 kB/s.
            let tip: slint::SharedString = format!(
                "{label}: {}\npeak {} over the last minute",
                utils::to_human_speed(now),
                utils::to_human_speed(peak)
            )
            .as_str()
            .into();

            if label == "DL" {
                window.set_chart_down(path);
                window.set_chart_down_tip(tip);
            } else {
                window.set_chart_up(path);
                window.set_chart_up_tip(tip);
            }
        }
    }

    // The tray tooltip: what is running, and how fast. Reuses the counts and
    // rates computed above rather than recomputing on the same tick.
    //
    // The state words come from the translator, so the tooltip follows the
    // language like everything else. "DL"/"UL" do not - they are read as
    // symbols. They used to be shared with the status bar, which now shows the
    // two rates against arrow glyphs instead; a tray tooltip is one line of
    // text with no room for a glyph, so it keeps the abbreviations.
    let tray_tip = {
        let rates = format!(
            "DL: {}, UL: {}",
            utils::to_human_speed(down),
            utils::to_human_speed(up)
        );
        let tr = ui.tr.borrow();
        format!(
            "{n_downloading} {}, {n_seeding} {} - {rates}",
            tr.i18n("state_downloading"),
            tr.i18n("state_uploading"),
        )
    };

    // Only on a change: setting it re-registers the icon with the shell
    // (NIM_MODIFY on Windows, a D-Bus property change under
    // StatusNotifierItem), and while nothing is transferring the string is
    // identical every second.
    if let Some(tray) = ui.tray.borrow().as_ref()
        && tray.get_rates() != tray_tip.as_str()
    {
        tray.set_rates(tray_tip.as_str().into());
    }
    window.set_dht_nodes(
        ui.session
            .dht_nodes()
            .map_or_else(|| String::from("-"), |n| n.to_string())
            .into(),
    );
    window.set_selected_count(selected.len() as i32);

    // Details follow the first selected row, matching the Win32 panel. A
    // selection the current filter hides leaves them as they are.
    //
    // A click has usually switched the panel already; this catches the cases
    // that do not go through one, such as the selected torrent being replaced
    // by a filter change. The tab itself is re-read only once it is settled.
    let first = rows.iter().find(|r| selected.contains(&r.info_hash));
    if (first.is_some() || selected.is_empty())
        && show_selection_details(window, ui, first)
        && let Some(first) = first
    {
        refresh_detail_tab(window, ui, &first.info_hash);
    }

    *ui.rows.borrow_mut() = rows;
}

/// Fill the details panel from `first`, the first selected torrent, or clear
/// it when there is none. Returns what `switch_details` does: whether the panel
/// was already on that torrent.
fn show_selection_details(window: &MainWindow, ui: &Rc<Ui>, first: Option<&TorrentStatus>) -> bool {
    let Some(first) = first else {
        clear_details(window, &ui.tr.borrow());
        forget_details(window, ui);
        return false;
    };
    set_details(window, first, &ui.tr.borrow());
    set_pieces(window, ui, &first.info_hash);
    switch_details(window, ui, &first.info_hash)
}

/// Point the details panel at `hash`, and say whether it was already there.
///
/// Returns `true` when nothing changed, so a caller that refreshes on a timer
/// can go straight on to re-reading the numbers for the torrent already shown.
///
/// Called from the click path and the tab strip as well as the refresh tick.
/// It used to be the tick alone, which meant a switch left the previous
/// torrent's peers and trackers on screen for up to a second - the delay that
/// looked like a slow load and was really nothing happening yet.
fn switch_details(window: &MainWindow, ui: &Rc<Ui>, hash: &str) -> bool {
    if ui.detail_hash.borrow().as_deref() == Some(hash) {
        return true;
    }
    *ui.detail_hash.borrow_mut() = Some(hash.to_string());

    // The previous torrent's files and peers are not this one's, and leaving
    // them up would show the wrong rows until the new ones arrived.
    clear_detail_tabs(window);
    // A row index means nothing once the list underneath it changes - and an
    // editor left open on it would be editing the wrong torrent's tracker.
    window.set_tracker_selected(-1);
    window.set_tracker_editing_row(-1);
    window.set_details_loading(true);

    // Deferred by one turn of the event loop. `refresh_detail_tab` reads the
    // torrent's files, peers and trackers on this thread, so calling it here
    // would block before anything was painted - the veil would go up and come
    // down inside a frame that was never drawn.
    let weak = window.as_weak();
    let ui = ui.clone();
    let hash = hash.to_string();
    slint::Timer::single_shot(std::time::Duration::ZERO, move || {
        let Some(window) = weak.upgrade() else { return };
        // Something may have moved on while this was waiting; whatever did
        // raised its own veil and owns it now.
        if ui.detail_hash.borrow().as_deref() != Some(hash.as_str()) {
            return;
        }
        refresh_detail_tab(&window, &ui, &hash);
        window.set_details_loading(false);
    });
    false
}

/// Forget which torrent the panel was showing, and empty it.
fn forget_details(window: &MainWindow, ui: &Rc<Ui>) {
    clear_detail_tabs(window);
    *ui.detail_hash.borrow_mut() = None;
    window.set_details_loading(false);
}

/// Fill in whichever detail tab is on screen.
///
/// Only the visible one: peers() and tracker_rows() are per-torrent queries and
/// this runs every second, so filling all three would pay for two nobody is
/// looking at. Tab order matches the TabWidget - Overview, Files, Peers,
/// Surface what the session has been queuing up: finished downloads and
/// errors. Port of the two loops at the end of mainwindow.rs::refresh.
///
/// Both queues must be drained every tick whether or not anything is shown,
/// or they grow without bound.
fn drain_notifications(window: &MainWindow, ui: &Rc<Ui>) {
    use crate::bittorrent::session::SessionEvent;

    let notify = ui.cfg.get_bool(crate::core::toast::ENABLED_KEY);
    // try_recv, not recv: this runs on the UI thread and must never block.
    // Drained whether or not anything is shown - the channel behind it grows
    // otherwise, so turning notifications off must not turn draining off too.
    //
    // The borrow ends with each `let`, not at the end of the body: a handler
    // below that reached back into the queue would otherwise panic on a second
    // borrow rather than misbehave visibly.
    // Collected rather than toasted one by one: a batch add raises one event
    // per torrent and they all arrive in the same drain, so N toasts would
    // replace each other and only the last would ever be read.
    let mut added: Vec<String> = Vec::new();
    let mut duplicates: Vec<String> = Vec::new();
    let mut had_error = false;

    loop {
        let Ok(event) = ui.events.borrow().try_recv() else {
            break;
        };

        match event {
            SessionEvent::TorrentCompleted { name, .. } if notify => {
                // A real desktop notification, not the in-app toast: a finished
                // download is worth seeing when the window is behind something
                // else. No-op off Windows for now - see core::toast.
                tracing::info!("showing completion notification: {name}");
                crate::core::toast::download_complete(
                    &ui.tr.borrow().i18n("download_complete"),
                    &name,
                );
            }
            // A toast rather than a message box: these arrive from background
            // work, and a modal stealing focus mid-download is worse than a
            // message that fades. Already logged where it was raised.
            SessionEvent::Error(err) => {
                had_error = true;
                toast(window, &err.text(&ui.tr.borrow()), true);
            }
            // Confirmation that the add actually happened. Failures already
            // arrive as Error above, so between the two every add says
            // something - silence used to be the only outcome either way.
            SessionEvent::TorrentAdded { name, .. } => added.push(name),
            SessionEvent::TorrentDuplicate { name, .. } => duplicates.push(name),
            _ => {}
        }
    }

    // An error in the same drain keeps the toast: show_toast replaces rather
    // than queues, and "added 3 torrents" over the top of a failure is how a
    // failure goes unnoticed.
    if had_error {
        return;
    }

    let tr = ui.tr.borrow();

    // Two clauses rather than a string per combination: "added" and "already
    // there" are independent counts and a batch can produce both.
    let mut parts: Vec<String> = Vec::new();
    match added.len() {
        0 => {}
        1 => parts.push(tr.i18n1("torrent_added", &added[0])),
        n => parts.push(tr.i18n1("torrents_added", &n.to_string())),
    }
    if !duplicates.is_empty() {
        parts.push(tr.i18n1("torrents_duplicate", &duplicates.len().to_string()));
    }
    // A migration speaks for itself when it finishes. Without this a run of a
    // few thousand torrents toasts on every UI tick for the whole import.
    if ui.migrating.load(std::sync::atomic::Ordering::Relaxed) {
        // Several quiet drains in a row, with the worker finished, mean the
        // backlog really is gone - then the next torrent added by hand says so
        // again. Anything arriving resets the count.
        const QUIET_DRAINS: u8 = 3;
        if added.is_empty() && duplicates.is_empty() {
            if ui.migrate_done.load(std::sync::atomic::Ordering::Relaxed) {
                ui.migrate_quiet.set(ui.migrate_quiet.get().saturating_add(1));
                if ui.migrate_quiet.get() >= QUIET_DRAINS {
                    ui.migrating.store(false, std::sync::atomic::Ordering::Relaxed);
                }
            }
        } else {
            ui.migrate_quiet.set(0);
        }
        return;
    }

    if !parts.is_empty() {
        toast(window, &parts.join(" - "), false);
    }
}

use crate::ui::filetree::{TreeRow, file_kind, file_tree};

/// Drop every row under a folder that is shut.
///
/// The folder row itself stays - it is what you click to get the rest back.
/// Positional rather than path-based: everything below a folder row and deeper
/// than it IS its contents, which is cheaper than asking each row who its
/// parent is, and holds for nested folders without a second pass.
fn prune<'a>(rows: Vec<TreeRow<'a>>, collapsed: &HashSet<String>) -> Vec<TreeRow<'a>> {
    let mut out = Vec::with_capacity(rows.len());
    // Depth of the shut folder we are currently inside, if any.
    let mut hide_below: Option<usize> = None;
    for row in rows {
        if let Some(depth) = hide_below {
            if row.depth > depth {
                continue;
            }
            hide_below = None;
        }
        if row.index.is_none() && collapsed.contains(&row.path) {
            hide_below = Some(row.depth);
        }
        out.push(row);
    }
    out
}

/// Is this file somewhere under `folder` - a [`TreeRow`] path, `/`-joined -
/// at any depth? An empty folder is the whole torrent.
fn in_folder(path: &str, folder: &str) -> bool {
    folder.is_empty()
        || path
            .replace('\\', "/")
            .strip_prefix(folder)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Take `item` out of `set` if it is there, put it in if it is not.
fn toggle<T: Eq + std::hash::Hash>(set: &mut HashSet<T>, item: T) {
    if !set.remove(&item) {
        set.insert(item);
    }
}

/// Do these rows differ from the ones the list is already showing?
///
/// The detail lists each built a brand-new model every tick, which Slint reads
/// as a complete change: the whole list re-laid-out and repainted once a
/// second, even when not one value in it had moved. Comparing first walks a
/// list that is already in memory, which is nothing beside rasterising it.
fn list_changed<T>(current: &ModelRc<T>, rows: &[T]) -> bool
where
    T: Clone + PartialEq + 'static,
{
    current.iter().ne(rows.iter().cloned())
}

/// Order the Peers tab by one of its columns, numbers by value rather than by
/// their formatted text. Stable, so ties keep the session's address order.
fn sort_peers(
    peers: &mut [(crate::bittorrent::session::PeerEntry, (Option<String>, String))],
    column: usize,
    ascending: bool,
) {
    let ip = |a: &str| a.parse::<std::net::SocketAddr>().ok();
    peers.sort_by(|(a, ga), (b, gb)| {
        let order = match column {
            1 => ga.1.cmp(&gb.1),
            2 => a.state.cmp(&b.state),
            3 => a.fetched_bytes.cmp(&b.fetched_bytes),
            4 => a.pieces.cmp(&b.pieces),
            5 => a.client.to_lowercase().cmp(&b.client.to_lowercase()),
            6 => a.connection.cmp(&b.connection),
            7 => a.progress.total_cmp(&b.progress),
            8 => a.uploaded_bytes.cmp(&b.uploaded_bytes),
            _ => ip(&a.addr).cmp(&ip(&b.addr)).then_with(|| a.addr.cmp(&b.addr)),
        };
        if ascending { order } else { order.reverse() }
    });
}

fn refresh_detail_tab(window: &MainWindow, ui: &Rc<Ui>, hash: &str) {
    // Not while a tracker URL is being edited. This runs on the one-second
    // tick, and rebuilding the model replaces the row - taking the text field
    // and the caret with it, so the edit could never be finished.
    if window.get_current_tab() == 3 && window.get_tracker_editing_row() >= 0 {
        return;
    }

    if window.get_current_tab() != 4 {
        // Leaving the tab: coming back asks again.
        ui.plugin_details_asked.borrow_mut().clear();
    }
    match window.get_current_tab() {
        4 => {
            if *ui.plugin_details_asked.borrow() != hash {
                *ui.plugin_details_asked.borrow_mut() = hash.to_owned();
                crate::plugins::ui::request_details(hash, crate::plugins::ui::Origin::Desktop);
            }
            let lines: Vec<PluginDetailLine> = crate::plugins::ui::details_sections(hash)
                .into_iter()
                .flat_map(|section| {
                    let heading = PluginDetailLine {
                        heading: true,
                        label: section.title.into(),
                        value: SharedString::new(),
                    };
                    std::iter::once(heading).chain(section.rows.into_iter().map(|(label, value)| PluginDetailLine {
                        heading: false,
                        label: label.into(),
                        value: value.into(),
                    }))
                })
                .collect();
            if list_changed(&window.get_plugin_details(), &lines) {
                window.set_plugin_details(ModelRc::new(VecModel::from(lines)));
            }
        }
        1 => {
            let files = ui.session.files(hash);
            // One read for the whole list rather than one per row.
            let stored = ui.session.file_priorities(hash);
            let tr = ui.tr.borrow();
            let collapsed = ui.detail_collapsed.borrow();
            let rows: Vec<FileEntryRow> = prune(
                file_tree(files.iter().map(|f| f.name.as_str())),
                &collapsed,
            )
            .into_iter()
            .map(|row| {
                let TreeRow {
                    index,
                    depth,
                    name,
                    path,
                    guides,
                    last,
                } = row;
                match index {
                    Some(index) => {
                        // A file left out of the download is at Skip whatever
                        // the priority table says - the include toggle and the
                        // priority are two views of one setting.
                        let level = if files[index].included {
                            stored
                                .get(&files[index].index)
                                .copied()
                                .unwrap_or(session::PRIORITY_NORMAL)
                        } else {
                            session::PRIORITY_SKIP
                        };
                        FileEntryRow {
                            // The torrent's index, which the priority callback
                            // stores by - `index` is the row's place in a list
                            // that hidden padding files are missing from.
                            index: files[index].index as i32,
                            depth: depth as i32,
                            name: name.into(),
                            size: utils::to_human_file_size(files[index].length as i64).into(),
                            progress: files[index].progress,
                            included: files[index].included,
                            priority: level as i32,
                            priority_name: ui_string(&tr, priority_key(level)),
                            path: SharedString::new(),
                            expanded: false,
                            guides: guides as i32,
                            last,
                            kind: file_kind(name) as i32,
                            partial: false,
                        }
                    }
                    None => FileEntryRow {
                        index: -1,
                        depth: depth as i32,
                        name: name.into(),
                        size: SharedString::new(),
                        progress: 0.0,
                        included: true,
                        priority: -1,
                        priority_name: SharedString::new(),
                        expanded: !collapsed.contains(&path),
                        path: path.into(),
                        guides: guides as i32,
                        last,
                        kind: 0,
                        partial: false,
                    },
                }
            })
            .collect();
            drop(collapsed);
            drop(tr);
            if list_changed(&window.get_detail_files(), &rows) {
                window.set_detail_files(ModelRc::new(VecModel::from(rows)));
            }

            // Whatever plugins are offering right now. Cheap and empty in the
            // usual case - no plugins, or none that add anything here - and
            // compared before it is set so a menu nobody changed does not
            // repaint the tab.
            let menu = menu_rows(crate::plugins::ui::file_menu_items());
            if list_changed(&window.get_file_menu_items(), &menu) {
                window.set_file_menu_items(ModelRc::new(VecModel::from(menu)));
            }
        }
        2 => {
            // Same GeoIP database the Win32 peers list uses; an unknown
            // address just leaves the column blank.
            let mut peers: Vec<_> = ui
                .session
                .peers(hash)
                .into_iter()
                .map(|p| {
                    let geo = ui.geoip.lookup(&p.addr).unwrap_or_default();
                    (p, geo)
                })
                .collect();
            if let Some((column, ascending)) = ui.peer_sort.get() {
                sort_peers(&mut peers, column, ascending);
            }
            let rows: Vec<PeerEntryRow> = peers
                .into_iter()
                .map(|(p, (iso, country))| {
                    PeerEntryRow {
                        addr: p.addr.as_str().into(),
                        flag: iso.and_then(|iso| ui.flags.get(&iso)).unwrap_or_default(),
                        country: country.as_str().into(),
                        status: p.state.as_str().into(),
                        downloaded: utils::to_human_file_size(p.fetched_bytes as i64).into(),
                        pieces: p.pieces.to_string().into(),
                        client: p.client.as_str().into(),
                        connection: peer_connection(&p.connection).into(),
                        progress: format!("{:.1}%", p.progress * 100.0).into(),
                        uploaded: utils::to_human_file_size(p.uploaded_bytes as i64).into(),
                    }
                })
                .collect();
            if list_changed(&window.get_detail_peers(), &rows) {
                window.set_detail_peers(ModelRc::new(VecModel::from(rows)));
            }
        }
        3 => {
            let tr2 = ui.tr.borrow();
            let rows: Vec<TrackerEntryRow> = ui
                .session
                .tracker_rows(hash, &ui.tr.borrow())
                .into_iter()
                .map(|t| TrackerEntryRow {
                    url: t.label.as_str().into(),
                    status: t.status.as_str().into(),
                    seeds: t
                        .seeders
                        .map_or_else(|| String::from("-"), |v| v.to_string())
                        .into(),
                    leeches: t
                        .leechers
                        .map_or_else(|| String::from("-"), |v| v.to_string())
                        .into(),
                    fails: t.fails.to_string().into(),
                    next_announce: format_next_announce(t.next_announce).into(),
                    indented: matches!(t.kind, crate::bittorrent::session::TrackerRowKind::Tracker),
                })
                .collect();
            if list_changed(&window.get_detail_trackers(), &rows) {
                window.set_detail_trackers(ModelRc::new(VecModel::from(rows)));
            }

            // Tier names, ending in "New tier" - so choosing the last entry is
            // how a tier gets added, and there is no separate button for it.
            let count = ui.session.tracker_tiers(hash).len();
            let names: Vec<SharedString> = (0..count)
                .map(|i| SharedString::from(format!("{} #{i}", ui_string(&tr2, "tier"))))
                .chain(std::iter::once(ui_string(&tr2, "new_tier")))
                .collect();
            // "New tier" is the last entry and the default: adding to an
            // existing tier is the deliberate choice, and joining a tier by
            // accident changes the announce order of trackers that were
            // already there.
            //
            // A pick made by hand survives the one-second redraw, which is why
            // this compares the length rather than resetting outright - but a
            // change in the number of tiers has moved what every index means,
            // so it goes back to the default.
            let last = names.len() as i32 - 1;
            let unchanged = window.get_tracker_tier_names().row_count() == names.len();
            let picked = if unchanged {
                window.get_tracker_tier_index().clamp(0, last)
            } else {
                last
            };
            window.set_tracker_tier_names(ModelRc::new(VecModel::from(names)));
            window.set_tracker_tier_index(picked);
        }
        // Overview needs nothing beyond what set_details already wrote.
        _ => {}
    }
}

/// Empty the Files, Peers and Trackers models.
///
/// Separate from [`clear_details`] because these are list models rather than
/// scalar properties, and the selection-change path clears them at a different
/// moment from the text fields.
fn clear_detail_tabs(window: &MainWindow) {
    window.set_detail_files(ModelRc::new(VecModel::from(Vec::<FileEntryRow>::new())));
    window.set_detail_peers(ModelRc::new(VecModel::from(Vec::<PeerEntryRow>::new())));
    window.set_detail_trackers(ModelRc::new(VecModel::from(Vec::<TrackerEntryRow>::new())));
}

/// "in 4m", or a dash when the tracker has not scheduled one.
fn format_next_announce(at: Option<std::time::SystemTime>) -> String {
    let Some(at) = at else {
        return String::from("-");
    };
    match at.duration_since(std::time::SystemTime::now()) {
        Ok(left) if left.as_secs() >= 60 => format!("in {}m", left.as_secs() / 60),
        Ok(left) => format!("in {}s", left.as_secs()),
        // Already due; the announce is in flight or about to be.
        Err(_) => String::from("now"),
    }
}

/// Fill the Overview tab from one torrent's status.
///
/// Formatting happens here rather than in the markup: Slint has no number
/// formatting, and these are the same helpers the list columns use.
fn set_details(window: &MainWindow, t: &TorrentStatus, tr: &Translator) {
    window.set_d_name(t.name.as_str().into());

    // Which hashes a torrent has is what tells v1, v2 and hybrid apart, so the
    // labels come from that rather than from a separate "format" field.
    //
    // The version suffix only appears when there is something to distinguish:
    // a plain v1 torrent - still most of what exists - keeps the bare "Info
    // hash" it has always shown. "(v1)"/"(v2)" are protocol version numbers,
    // not prose, so they stay literal in every language, exactly like the
    // mode_v1 / mode_v2 entries in the create dialog.
    let hash_label = tr.i18n("info_hash");
    let (label, value, label2, value2) = match (&t.info_hash_v1, &t.info_hash_v2) {
        (Some(v1), Some(v2)) => (
            format!("{hash_label} (v1)"),
            v1.as_str(),
            format!("{hash_label} (v2)"),
            v2.as_str(),
        ),
        (None, Some(v2)) => (format!("{hash_label} (v2)"), v2.as_str(), String::new(), ""),
        (Some(v1), None) => (hash_label, v1.as_str(), String::new(), ""),
        // Metadata not resolved yet: the id is all there is to show.
        (None, None) => (hash_label, t.info_hash.as_str(), String::new(), ""),
    };
    // Re-fit the divider when the torrent on show changes, not on every tick:
    // the hashes are the widest thing in the panel and a different torrent can
    // need a different width, but re-fitting every second would undo a drag of
    // the divider a second after making it.
    let changed = window.get_d_hash() != value || window.get_d_hash2() != value2;

    window.set_d_hash_label(label.into());
    window.set_d_hash(value.into());
    window.set_d_hash2_label(label2.into());
    window.set_d_hash2(value2.into());

    if changed {
        fit_overview(window);
    }
    window.set_d_save_path(t.save_path.as_str().into());
    // The same translated state the list column shows, or the error if there
    // is one. (An earlier version read `t.error.is_empty().then(|| "")`, which
    // yields Some("") for a healthy torrent - so Status rendered blank.)
    window.set_d_status(if t.error.is_empty() {
        format::state_text(tr, t).into()
    } else {
        t.error.as_str().into()
    });
    window.set_d_downloaded(utils::to_human_file_size(t.all_time_download).into());
    window.set_d_uploaded(utils::to_human_file_size(t.all_time_upload).into());
    window.set_d_ratio(format!("{:.2}", t.ratio).into());
    window.set_d_peers(format!("{} ({})", t.peers_current, t.peers_total).into());
    window.set_d_added(format::date_text(&t.added_on).into());
    window.set_d_completed(format::opt_date_text(&t.completed_on).into());
}

/// Paint the Overview's pieces map for one torrent.
///
/// Kept out of `set_details`, which formats a `TorrentStatus` and has no
/// business reaching into the session: this comes from the engine's live
/// bitfield, not from the row.
fn set_pieces(window: &MainWindow, ui: &Rc<Ui>, hash: &str) {
    // One column per pixel the bar actually has. Logical pixels: asking for
    // more columns than the bar can draw would just be resampled away again.
    let columns = window.get_d_pieces_width().max(0.0) as usize;
    let map = ui.session.piece_map(hash, columns);
    window.set_d_pieces(pieces_image(&map.have));
    window.set_d_pieces_inflight(pieces_image(&map.inflight));
}

/// One pixel per column, white, with alpha set to how much of that column is
/// held. The colour is applied by `colorize` in the markup, so the theme stays
/// in the markup rather than being duplicated here.
fn pieces_image(map: &[u8]) -> slint::Image {
    if map.is_empty() {
        return slint::Image::default();
    }
    let rgba: Vec<u8> = map.iter().flat_map(|&v| [255, 255, 255, v]).collect();
    slint::Image::from_rgba8(slint::SharedPixelBuffer::clone_from_slice(
        &rgba,
        map.len() as u32,
        1,
    ))
}

/// Blank the Overview fields, for when nothing is selected.
fn clear_details(window: &MainWindow, tr: &Translator) {
    for set in [
        MainWindow::set_d_name,
        MainWindow::set_d_hash,
        MainWindow::set_d_save_path,
        MainWindow::set_d_status,
        MainWindow::set_d_downloaded,
        MainWindow::set_d_uploaded,
        MainWindow::set_d_ratio,
        MainWindow::set_d_peers,
        MainWindow::set_d_added,
        MainWindow::set_d_completed,
    ] {
        set(window, SharedString::from("-"));
    }
    // The first label keeps its plain form rather than going blank - the row
    // is still drawn, and a value with no label beside it reads as a bug.
    window.set_d_hash_label(tr.i18n("info_hash").into());
    // The SECOND one does go empty: that is what hides the row, so a hybrid's
    // "(v2)" does not linger over the next selection.
    window.set_d_hash2(SharedString::new());
    window.set_d_hash2_label(SharedString::new());
    window.set_d_pieces(slint::Image::default());
    window.set_d_pieces_inflight(slint::Image::default());
}

/// Click, ctrl-click and shift-click, over a selection the model owns.
///
/// `StandardTableView` has no multi-select at all - it tracks one current row
/// and offers no way to extend a selection - so there is nothing to delegate
/// to and the whole thing is done here.
fn wire_selection(window: &MainWindow, ui: &Rc<Ui>, model: &Rc<VecModel<Row>>) {
    let (w, u, m) = (window.as_weak(), ui.clone(), model.clone());
    {
        let (w, u, m) = (window.as_weak(), ui.clone(), model.clone());
        window.on_select_all(move || {
            // Every row currently in the model, which is the filtered view -
            // Ctrl+A selecting torrents a filter is hiding would be a nasty
            // surprise on the next Delete.
            let all: Vec<String> = u.rows.borrow().iter().map(|r| r.info_hash.clone()).collect();
            if all.is_empty() {
                return;
            }
            {
                let mut selected = u.selected.borrow_mut();
                selected.clear();
                selected.extend(all);
            }
            // Anchor at the top so a following Shift+click extends from there
            // rather than from wherever the last single click landed.
            *u.anchor.borrow_mut() = 0;
            if let Some(window) = w.upgrade() {
                repaint_selection(&window, &u, &m);
            }
        });
    }

    {
        let (u, m, w) = (ui.clone(), model.clone(), window.as_weak());
        window.on_clear_selection(move || {
            if u.selected.borrow().is_empty() {
                return;
            }
            u.selected.borrow_mut().clear();
            if let Some(window) = w.upgrade() {
                // Also clears the detail tabs - it calls clear_details when
                // nothing is selected.
                repaint_selection(&window, &u, &m);
            }
        });
    }

    {
        let (w, u) = (window.as_weak(), ui.clone());
        // Only the visible tab is filled, so the one just revealed is empty
        // until something fills it. That used to be the next refresh tick,
        // which is why clicking Peers or Trackers sat blank for up to a
        // second before the rows appeared.
        window.on_tab_changed(move || {
            let (Some(window), Some(hash)) = (w.upgrade(), u.detail_hash.borrow().clone()) else {
                return;
            };
            refresh_detail_tab(&window, &u, &hash);
        });
    }
    {
        // Issue #56. Same toggle as the torrent list's header; refilled at
        // once rather than on the next tick.
        let (w, u) = (window.as_weak(), ui.clone());
        window.on_peers_sort(move |column| {
            // -1 is a double-click: back to address order.
            let ascending = !matches!(u.peer_sort.get(), Some((c, true)) if c as i32 == column);
            u.peer_sort.set((column >= 0).then_some((column as usize, ascending)));
            let Some(window) = w.upgrade() else { return };
            window.set_peers_sort_column(column);
            window.set_peers_sort_ascending(ascending);
            if let Some(hash) = u.detail_hash.borrow().clone() {
                refresh_detail_tab(&window, &u, &hash);
            }
        });
    }
    {
        let w = window.as_weak();
        window.on_edit_tracker(move || {
            let Some(window) = w.upgrade() else { return };
            // Turn the selected row into a text field. The row index is what
            // the markup keys off, and the text lives beside it because the
            // row model is rebuilt every second.
            window.set_tracker_edit_text(window.get_tracker_target());
            window.set_tracker_editing_row(window.get_tracker_selected());
        });
    }
    {
        let (w, u) = (window.as_weak(), ui.clone());
        window.on_commit_tracker_edit(move || {
            let (Some(window), Some(_)) = (w.upgrade(), u.detail_hash.borrow().clone()) else {
                return;
            };
            let from = window.get_tracker_target().to_string();
            let to = window.get_tracker_edit_text().to_string();
            // Closed first, so the row goes back to being a row whether or not
            // the new URL was accepted - leaving the field open on a rejected
            // edit would look like the click did nothing.
            window.set_tracker_editing_row(-1);
            if to.trim() == from {
                return;
            }
            // Asked on APPLY, not when the field opened: until now nothing has
            // changed, and a question about an edit nobody has finished making
            // is a question about nothing.
            let heading = u.tr.borrow().i18n("confirm_tracker_edit");
            let weak = window.as_weak();
            open_confirm(&u, CONFIRM_TRACKER_KEY, heading, to.clone(), "", ("yes", None), move |u, _| {
                let Some(hash) = u.detail_hash.borrow().clone() else { return };
                let Some(window) = weak.upgrade() else { return };
                if u.session.edit_tracker(&hash, &from, &to) {
                    toast(&window, &u.tr.borrow().i18n("edit_tracker"), false);
                } else {
                    toast(&window, &u.tr.borrow().i18n("tracker_url_invalid"), true);
                }
            });
        });
    }
    {
        let (w, u) = (window.as_weak(), ui.clone());
        window.on_remove_tracker(move || {
            let (Some(window), Some(_)) = (w.upgrade(), u.detail_hash.borrow().clone()) else {
                return;
            };
            let url = window.get_tracker_target().to_string();
            let heading = u.tr.borrow().i18n1("confirm_remove_tracker", &url);
            let weak = window.as_weak();
            open_confirm(&u, CONFIRM_TRACKER_KEY, heading, String::new(), "", ("yes", None), move |u, _| {
                let Some(hash) = u.detail_hash.borrow().clone() else { return };
                u.session.remove_tracker(&hash, &url);
                // Whatever was being edited is gone with the row.
                if let Some(window) = weak.upgrade() {
                    window.set_tracker_editing_row(-1);
                }
            });
        });
    }
    {
        let (w, u) = (window.as_weak(), ui.clone());
        window.on_add_tracker(move || {
            let (Some(window), Some(hash)) = (w.upgrade(), u.detail_hash.borrow().clone()) else {
                return;
            };
            let url = window.get_new_tracker().to_string();
            // The picker's last entry is "new tier", and its index is one past
            // the last real tier - which is exactly what `add_tracker` reads as
            // "make a new one", so no special case is needed here.
            let tier = window.get_tracker_tier_index().max(0) as usize;
            if u.session.add_tracker(&hash, url.trim(), tier) {
                window.set_new_tracker(SharedString::new());
                // The torrent is being re-added, so the list it is about to
                // redraw from is briefly the old one. The one-second tick
                // picks the new tracker up.
                toast(&window, &u.tr.borrow().i18n("add_tracker"), false);
            } else {
                // Refused by the scheme check, which is the only way this
                // fails without touching the disk.
                toast(&window, &u.tr.borrow().i18n("tracker_url_invalid"), true);
            }
        });
    }
    {
        let (w, u) = (window.as_weak(), ui.clone());
        // A file's priority, picked from its menu. Redrawn now rather than on
        // the one-second tick: a cell that does not change when clicked reads
        // as a dead control.
        window.on_set_file_priority(move |index, level| {
            let (Some(window), Some(hash)) = (w.upgrade(), u.detail_hash.borrow().clone()) else {
                return;
            };
            u.session.set_file_priority(&hash, index.max(0) as usize, level.into());
            refresh_detail_tab(&window, &u, &hash);
        });
    }

    {
        let (w, u) = (window.as_weak(), ui.clone());
        window.on_file_open(move |row| {
            let Some(window) = w.upgrade() else { return };
            // The row number, because that is what the list knows. A folder row
            // has no file behind it and nothing to open.
            let Ok(row) = usize::try_from(row) else { return };
            let Some(entry) = window.get_detail_files().row_data(row) else {
                return;
            };
            let Ok(index) = usize::try_from(entry.index) else { return };

            let hash = window.get_d_hash().to_string();
            let Some(path) = u.session.file_path(&hash, index) else {
                tracing::warn!("no path for file {index} of {hash}");
                return;
            };
            // Not checked for existence first: a file that is not there yet
            // fails in the shell's own words, which say more than a toast
            // guessing why could. `open_target` logs a failure itself.
            utils::open_target(&path.to_string_lossy());
        });
    }

    {
        let (w, u) = (window.as_weak(), ui.clone());
        window.on_toggle_detail_folder(move |path| {
            toggle(&mut u.detail_collapsed.borrow_mut(), path.to_string());
            // Redrawn now rather than left to the one-second tick: a fold that
            // takes up to a second to happen reads as a click that missed.
            let Some(window) = w.upgrade() else { return };
            let hash = window.get_d_hash().to_string();
            if !hash.is_empty() {
                refresh_detail_tab(&window, &u, &hash);
            }
        });
    }

    window.on_row_pressed(move |index, ctrl, shift| {
        let index = index.max(0) as usize;
        let hashes: Vec<String> = u
            .rows
            .borrow()
            .iter()
            .map(|r| r.info_hash.clone())
            .collect();
        let Some(hash) = hashes.get(index).cloned() else {
            return;
        };

        {
            let mut selected = u.selected.borrow_mut();
            if shift {
                let anchor = *u.anchor.borrow();
                let (lo, hi) = (anchor.min(index), anchor.max(index));
                selected.clear();
                selected.extend(hashes[lo..=hi.min(hashes.len() - 1)].iter().cloned());
            } else if ctrl {
                toggle(&mut selected, hash);
                *u.anchor.borrow_mut() = index;
            } else {
                selected.clear();
                selected.insert(hash);
                *u.anchor.borrow_mut() = index;
            }
        }

        if let Some(window) = w.upgrade() {
            repaint_selection(&window, &u, &m);
        }
    });

    // Right-click selects the row under the cursor unless it is already part
    // of the selection - so a context menu on a multi-selection keeps it.
    let (w, u, m) = (window.as_weak(), ui.clone(), model.clone());
    window.on_context_menu(move |index| {
        let index = index.max(0) as usize;
        let hash = u.rows.borrow().get(index).map(|r| r.info_hash.clone());
        let Some(hash) = hash else { return };

        if !u.selected.borrow().contains(&hash) {
            let mut selected = u.selected.borrow_mut();
            selected.clear();
            selected.insert(hash);
            *u.anchor.borrow_mut() = index;
            drop(selected);
            if let Some(window) = w.upgrade() {
                repaint_selection(&window, &u, &m);
            }
        }

        // Labels are read here rather than cached: Preferences can add one
        // while the window is open, and the menu is about to be shown.
        if let Some(window) = w.upgrade() {
            window.set_ctx_label_names(menu_model(
                u.cfg.get_labels().into_iter().map(|l| l.name),
                &u.tr.borrow().i18n("none"),
            ));

            // Tags, and which of them the selection already carries. Ticked
            // only when EVERY selected torrent has it: a mixed selection reads
            // as unticked, and one click then puts the tag on all of them,
            // which is the useful direction.
            let tags = u.cfg.get_tags();
            let selected = u.targets();
            let on: Vec<bool> = tags
                .iter()
                .map(|tag| all_tagged(&u.cfg, &selected, tag.id))
                .collect();
            window.set_ctx_tag_names(ModelRc::new(VecModel::from(
                tags.into_iter()
                    .map(|t| SharedString::from(t.name))
                    .collect::<Vec<_>>(),
            )));
            window.set_ctx_tag_on(ModelRc::new(VecModel::from(on)));

            // Every submenu starts closed, or one left open stays open on the
            // next torrent.
            window.set_ctx_labels_open(false);
            window.set_ctx_queue_open(false);
            window.set_ctx_tags_open(false);
            window.set_ctx_ratio_open(false);
            window.set_ctx_seed_time_open(false);
            window.set_ctx_ratio_choices(limit_choices(
                &u,
                RATIO_PRESETS.iter().map(|r| format!("{r:.1}")),
            ));
            window.set_ctx_seed_time_choices(limit_choices(
                &u,
                SEED_TIME_PRESETS.iter().map(|m| match m {
                    m if m % 60 == 0 => format!("{}h", m / 60),
                    m => format!("{m}m"),
                }),
            ));
        }

        // Grey out whichever of Pause/Resume does not apply, judged by the
        // first selected torrent. Done here because this fires just before the
        // menu opens, so the state is never stale.
        let paused = u
            .rows
            .borrow()
            .iter()
            .find(|r| u.selected.borrow().contains(&r.info_hash))
            .map(|r| r.paused);
        if let Some(window) = w.upgrade() {
            window.set_ctx_can_pause(paused != Some(true));
            window.set_ctx_can_resume(paused != Some(false));
        }
    });
}

/// Re-flag the rows in place rather than waiting for the next tick, so a click
/// highlights immediately instead of up to a second later.
fn repaint_selection(window: &MainWindow, ui: &Rc<Ui>, model: &Rc<VecModel<Row>>) {
    let selected = ui.selected.borrow();
    for (i, status) in ui.rows.borrow().iter().enumerate() {
        let want = selected.contains(&status.info_hash);
        if let Some(mut row) = model.row_data(i)
            && row.selected != want
        {
            row.selected = want;
            model.set_row_data(i, row);
        }
    }
    window.set_selected_count(selected.len() as i32);

    show_selection_details(
        window,
        ui,
        ui.rows.borrow().iter().find(|r| selected.contains(&r.info_hash)),
    );

    // Ask for a frame explicitly. Mutating the model marks it dirty, but the
    // context-menu path then hands control to a NATIVE menu (muda ->
    // TrackPopupMenu on Windows), which runs a nested modal message loop - and
    // a dirty model that has not been drawn yet stays undrawn for as long as
    // that loop owns the thread. The result is a selection that is correct in
    // memory and a row that is still highlighted somewhere else on screen.
    window.window().request_redraw();
}

/// Ask what to do with the data, then remove.
///
/// Only Delete reaches this. The context menu's two Remove entries say which
/// they are and go straight to the session - a prompt on top of a choice
/// already made is just a second click.
/// The setting behind both removal prompts.
pub const CONFIRM_REMOVE_KEY: &str = "ui.confirm_remove_torrent";

/// Ask before removing, unless the user has said not to.
///
/// `files` is `None` when the caller did not say what should happen to the
/// downloaded data - Delete and the toolbar's trash - and the dialog offers
/// both. It is `Some(..)` from the context menu, whose two entries already
/// said which, so there the question is only whether it was meant.
fn open_remove_prompt(ui: &Rc<Ui>, files: Option<bool>) {
    let targets = ui.targets();
    if targets.is_empty() {
        return;
    }

    // The name when there is one, a count when there are several - a list of
    // twenty names would not fit and nobody reads it anyway.
    let subject = {
        let rows = ui.rows.borrow();
        if targets.len() == 1 {
            rows.iter()
                .find(|r| r.info_hash == targets[0])
                .map(|r| r.name.clone())
                .unwrap_or_else(|| targets[0].clone())
        } else {
            ui.tr
                .borrow()
                .i18n1("remove_n_torrents", &targets.len().to_string())
        }
    };

    let buttons = match files {
        // Nothing was said: offer both, with the safe one primary.
        None => ("remove_torrent", Some("remove_torrent_and_files")),
        // It was said: one button, worded as the menu entry was, so the
        // dialog confirms the thing that was actually clicked.
        Some(true) => ("remove_torrent_and_files", None),
        Some(false) => ("remove_torrent", None),
    };
    let (heading, note) = {
        let tr = ui.tr.borrow();
        (tr.i18n("remove_confirm"), tr.i18n("remove_keeps_files"))
    };
    open_confirm(ui, CONFIRM_REMOVE_KEY, heading, subject, &note, buttons, move |u, secondary| {
        // With one button the caller's choice stands; with two, the second
        // button is the one that takes the files.
        remove_all(u, &targets, files.unwrap_or(secondary));
    });
}

/// The setting behind the tracker prompts.
pub const CONFIRM_TRACKER_KEY: &str = "ui.confirm_tracker_change";

/// Ask a question, unless the user has said not to, then act.
///
/// `buttons` are the locale keys of the primary button and, when there is a
/// choice to make, the secondary one; `act` is told whether the secondary was
/// pressed. A tracker edit has only one thing it can do, so a second button
/// there would be a choice nobody is being offered.
///
/// With one button and the setting turned off, the caller already knows what
/// to do: it just happens. With two, the dialog is the only place the choice
/// can come from, so it is shown whatever the setting says.
fn open_confirm(
    ui: &Rc<Ui>,
    setting_key: &'static str,
    heading: String,
    subject: String,
    note: &str,
    (primary, secondary): (&str, Option<&str>),
    act: impl Fn(&Rc<Ui>, bool) + 'static,
) {
    if secondary.is_none() && !ui.cfg.get_bool(setting_key) {
        act(ui, false);
        return;
    }

    // A fresh dialog each time: the caller's targets are captured in `act`,
    // so re-using one would keep a previous selection alive.
    let dialog = match RemoveDialog::new() {
        Ok(d) => d,
        Err(err) => {
            tracing::error!("cannot create the confirmation dialog: {err}");
            // Asking was the point, but refusing to act because a window would
            // not open is worse: the user asked for this. Not with two
            // buttons, though - then nobody has said which.
            if secondary.is_none() {
                act(ui, false);
            }
            return;
        }
    };

    {
        let tr = ui.tr.borrow();
        dialog.set_heading(heading.into());
        dialog.set_subject(subject.into());
        dialog.set_note(note.into());
        dialog.set_primary_text(ui_string(&tr, primary));
        dialog.set_secondary_text(secondary.map(|key| ui_string(&tr, key)).unwrap_or_default());
        if setting_key == CONFIRM_TRACKER_KEY {
            dialog.set_window_title(ui_string(&tr, "trackers"));
        }
    }

    {
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_chosen(move |secondary, remember| {
            if remember {
                u.cfg.set(setting_key, &false);
            }
            act(&u, secondary);
            if let Some(d) = weak.upgrade() {
                dismiss(&u, &d);
            }
        });
    }
    dialog.on_cancelled(closer(&dialog, ui));

    present(ui, &ui.remove_dialog, dialog);
}

fn remove_all(ui: &Rc<Ui>, targets: &[String], delete_files: bool) {
    for hash in targets {
        ui.session.remove(hash, delete_files);
    }
    tracing::info!(
        "removed {} torrent(s), data {}",
        targets.len(),
        if delete_files { "deleted" } else { "kept" }
    );
}

/// Menu and context-menu commands, dispatched by name.
fn wire_actions(window: &MainWindow, ui: &Rc<Ui>) {
    {
        let u = ui.clone();
        window.on_remove_prompt(move || open_remove_prompt(&u, None));
    }

    {
        let u = ui.clone();
        window.on_remove_confirm(move |files| open_remove_prompt(&u, Some(files)));
    }

    let (u, w) = (ui.clone(), window.as_weak());
    window.on_action(move |what| {
        let targets = u.targets();
        match what.as_str() {
            "pause" => targets.iter().for_each(|h| u.session.pause(h)),
            "resume" => targets.iter().for_each(|h| u.session.resume(h)),
            "pause-all" => u.session.set_all_paused(true),
            "resume-all" => u.session.set_all_paused(false),
            "recheck" => targets.iter().for_each(|h| u.session.recheck(h)),
            "queue-top" => move_in_queue(&u, &targets, QueueMove::Top),
            "queue-up" => move_in_queue(&u, &targets, QueueMove::Up),
            "queue-down" => move_in_queue(&u, &targets, QueueMove::Down),
            "queue-bottom" => move_in_queue(&u, &targets, QueueMove::Bottom),
            "reannounce" => targets.iter().for_each(|h| u.session.reannounce(h)),
            // The manual switch only. The schedule can also have the limits on,
            // and this must not silently turn that off - the scheduler will put
            // them straight back and the button would look broken.
            "alt-speed" => {
                let on = !u.cfg.get_bool("speed.alt_enabled");
                u.cfg.set("speed.alt_enabled", &on);
            }
            "copy-hash" => {
                if let Some(window) = w.upgrade() {
                    copy_to_clipboard(&window, &u, targets.join("\n"));
                }
            }
            "copy-magnet" => {
                let rows = u.rows.borrow();
                let magnets: Vec<String> = rows
                    .iter()
                    .filter(|r| targets.contains(&r.info_hash))
                    .map(|r| u.session.magnet_uri(&r.info_hash, &r.name))
                    .collect();
                drop(rows);
                if let Some(window) = w.upgrade() {
                    copy_to_clipboard(&window, &u, magnets.join("\n"));
                }
            }
            "move" => {
                let Some(dir) = pick_folder(&u, "move") else {
                    return;
                };
                for hash in &targets {
                    u.session.move_storage(hash, &dir);
                }
            }
            "set-location" => {
                // Starts in the torrent's current save path: the new location
                // is usually a sibling of the old one, not somewhere unrelated.
                let start = u
                    .rows
                    .borrow()
                    .iter()
                    .find(|r| targets.contains(&r.info_hash))
                    .map(|r| r.save_path.clone());
                let mut picker = rfd::FileDialog::new().set_title(u.tr.borrow().i18n("set_location"));
                if let Some(start) = start.filter(|p| std::path::Path::new(p).is_dir()) {
                    picker = picker.set_directory(start);
                }
                let Some(dir) = ask(picker, |p| p.pick_folder()) else {
                    return;
                };
                let dir = dir.to_string_lossy().into_owned();
                for hash in &targets {
                    u.session.set_location(hash, &dir);
                }
            }
            "rename" => {
                if let Some(hash) = targets.first() {
                    open_rename(&u, hash);
                }
            }
            "open-folder" => {
                let rows = u.rows.borrow();
                if let Some(row) = rows.iter().find(|r| targets.contains(&r.info_hash)) {
                    utils::open_and_select(std::path::Path::new(&row.save_path));
                }
            }
            "add-magnet" => open_add_magnet(&u),
            "add-torrent" => pick_and_queue_torrents(&u),
            "preferences" => open_preferences(&u),
            "about" => open_about(&u),
            "cli-help" => open_cli_help(&u),
            "check-update" => {
                // Runs even when the startup check is switched off:
                // this one was asked for.
                crate::updatechecker::check(
                    &u.session.handle(),
                    &u.cfg,
                    u.update_slot.clone(),
                    true,
                );
            }
            "create" => open_create_torrent(&u),
            "docs" => {
                utils::open_target(WEBSITE);
            }
            "plugin-docs" => {
                utils::open_target(PLUGIN_DOCS);
            }
            "exit" => {
                if let Some(window) = w.upgrade()
                    && request_close(&window, &u) == slint::CloseRequestResponse::HideWindow
                {
                    let _ = window.hide();
                }
            }
            // The dialogs are still Win32-only; the port lands them next.
            other => tracing::info!("action '{other}' is not implemented in the Slint UI yet"),
        }
    });

    // Remembered so the list comes back the way it was left. Written on
    // release rather than on every move: the markup fires this once the drag
    // ends, and a database write per mouse event would be absurd.
    // --- column sizing menu -------------------------------------------------
    {
        let (w, u) = (window.as_weak(), ui.clone());
        window.on_columns_reset(move |list| {
            let Some(window) = w.upgrade() else { return };
            let list = list.max(0) as usize;
            let widths = fit_to_content(
                &current_titles(&window, list),
                &visible_cells(&window, list),
            );
            put_widths(&window, list, &widths);
            save_widths(&u, list, &widths);
        });
    }

    // Double-clicking a column's edge fits that one column, which is what the
    // same gesture does in Explorer and every list that has ever had draggable
    // columns. Shares its measurement with "Reset width of columns", so the
    // two can never disagree about what a column needs.
    {
        let (w, u) = (window.as_weak(), ui.clone());
        window.on_column_fit(move |list, column| {
            let Some(window) = w.upgrade() else { return };
            let list = list.max(0) as usize;
            let column = column.max(0) as usize;
            let titles = current_titles(&window, list);
            if column >= titles.len() {
                return;
            }
            let fitted = fit_to_content(&titles, &visible_cells(&window, list));

            // Only this column moves: the gesture is about one edge, and
            // rewriting the others would undo widths set by hand next to it.
            let mut widths: Vec<f32> = match list {
                0 => window.global::<Cols>().get_w().iter().collect(),
                1 => window.global::<DCols>().get_files().iter().collect(),
                2 => window.global::<DCols>().get_peers().iter().collect(),
                _ => window.global::<DCols>().get_trackers().iter().collect(),
            };
            if widths.len() != fitted.len() {
                return;
            }
            widths[column] = fitted[column];
            put_widths(&window, list, &widths);
            if let Some(name) = RESIZABLE_LISTS.get(list) {
                u.cfg.set_column_width(name, column as i64, widths[column]);
            }
        });
    }

    {
        let (w, u) = (window.as_weak(), ui.clone());
        window.on_window_width_changed(move |_width| {
            let Some(window) = w.upgrade() else { return };
            fit_overview(&window);
            // Remembered so the next start opens at the same shape rather than
            // waiting for the first resize to settle it.
            u.cfg
                .set_persistent("ui.details_split", &window.get_details_split().to_string());
        });
    }

    // Moving a torrent-list column: from the header menu (a position), or by
    // dragging it (a point along the header, turned into a position here,
    // where the widths can be summed).
    {
        let (w, u) = (window.as_weak(), ui.clone());
        window.on_column_move_to(move |col, pos| {
            let Some(window) = w.upgrade() else { return };
            let current: Vec<i32> = window.global::<Cols>().get_order().iter().collect();
            let order = if col < 0 {
                DEFAULT_ORDER.to_vec()
            } else {
                move_column(&current, col, pos.max(0) as usize)
            };
            set_column_order(&window, &u, order);
        });
    }
    {
        let (w, u) = (window.as_weak(), ui.clone());
        window.on_column_dropped(move |col, x| {
            let Some(window) = w.upgrade() else { return };
            let cols = window.global::<Cols>();
            let widths: Vec<f32> = cols.get_w().iter().collect();
            let current: Vec<i32> = cols.get_order().iter().collect();
            let (pos, _) = drop_target(&widths, &current, col, x);
            set_column_order(&window, &u, move_column(&current, col, pos));
        });
    }
    {
        let w = window.as_weak();
        window.on_column_drag(move |col, x| {
            let Some(window) = w.upgrade() else { return };
            let cols = window.global::<Cols>();
            let widths: Vec<f32> = cols.get_w().iter().collect();
            let current: Vec<i32> = cols.get_order().iter().collect();
            cols.set_drop_x(drop_target(&widths, &current, col, x).1);
        });
    }

    {
        let u = ui.clone();
        window.on_column_resized(move |list, column, width| {
            // The markup sends the list as an index into RESIZABLE_LISTS;
            // anything else is a markup bug rather than something to store
            // under a wrong list id.
            if let Some(name) = RESIZABLE_LISTS.get(list.max(0) as usize) {
                u.cfg.set_column_width(name, column.max(0) as i64, width);
            }
        });
    }

    // Sorting is the model's job - `ListView` has no opinion about order.
    let (w, u) = (window.as_weak(), ui.clone());
    window.on_sort(move |column| {
        // A click on the sorted column flips it; a double-click (-1) goes back
        // to the session's own order.
        let ascending = !matches!(u.sort.get(), Some((c, true)) if c as i32 == column);
        u.sort.set((column >= 0).then_some((column as usize, ascending)));
        if let Some(window) = w.upgrade() {
            window.set_sort_column(column);
            window.set_sort_ascending(ascending);
        }
    });
}

/// Open the Add magnet link(s) dialog.
///
/// The dialog is a separate `Window`, which is what the Win32 build does and
/// what the platform expects. It is stashed on `Ui` so it stays alive while
/// shown; dismissing hides it rather than dropping it, because dropping a
/// window from inside its own callback is asking for trouble.
fn open_add_magnet(ui: &Rc<Ui>) {
    // Reuse the window if it is already up, so a second File > Add magnet does
    // not stack dialogs.
    if let Some(existing) = ui.magnet_dialog.borrow().as_ref() {
        let _ = existing.show();
        // Copied something since it was opened? Only into an empty box.
        if existing.get_links().trim().is_empty() {
            prefill_magnets_soon(existing);
        }
        return;
    }

    let Ok(dialog) = AddMagnetDialog::new()
        .inspect_err(|err| tracing::error!("cannot create the add-magnet dialog: {err}"))
    else {
        return;
    };

    {
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_accepted(move || {
            let Some(d) = weak.upgrade() else { return };
            // Shared with the Win32 dialog, so both accept bare info hashes.
            let links = crate::ui::torrentfile::parse_magnet_links(&d.get_links());
            if links.is_empty() {
                // Nothing recognisable - leave the dialog up rather than
                // closing it and silently doing nothing.
                tracing::info!("add magnet: no magnet links or info hashes in the input");
                return;
            }
            add_magnets(&u, links);
            d.set_links(SharedString::new());
            dismiss(&u, &d);
            show_next_pending(&u);
        });
    }

    dialog.on_cancelled(closer(&dialog, ui));

    let weak = dialog.as_weak();
    present(ui, &ui.magnet_dialog, dialog);
    if let Some(dialog) = weak.upgrade() {
        prefill_magnets_soon(&dialog);
    }
}

/// A magnet link on the clipboard is almost always why Add magnet was opened:
/// put it in the box - now, and again over the next second and a half.
///
/// Read through the dialog's own window: on Wayland the clipboard is read
/// through a window that is up, and with the main window in the tray the
/// dialog is the only one.
///
/// On Linux, read more than once because of Wayland, where the first read often cannot
/// succeed. A window just shown is not on the display yet. A program is told
/// what is on the clipboard only when one of its windows gets keyboard focus,
/// which comes a moment later - opened from the tray, or with the browser the
/// link was copied in still in front. And a clipboard listener made at that
/// moment cannot ask until the compositor has told it which keyboard is
/// ours. Each later read replaces what the one before put in the box, unless
/// the box has been typed in since; one that finds nothing keeps it.
fn prefill_magnets_soon(dialog: &AddMagnetDialog) {
    let filled = prefill_magnets(dialog);
    // Only where it helps: Windows and macOS tell a program what is on the
    // clipboard whenever it asks, and recent macOS may ask the user before
    // each read a program makes on its own.
    if cfg!(all(unix, not(target_os = "macos"))) {
        read_magnets_again(dialog.as_weak(), filled, &[250, 500, 750]);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use slint::winit_030::{EventResult, WinitWindowAccessor};
        // With the main window in the tray, this is the first window up.
        // (One filter per window: a reopen replaces it with the same.)
        dialog.window().on_winit_window_event(|window, _| {
            listen_to_clipboard(window);
            EventResult::Propagate
        });
    }
}

/// Listen to the Wayland clipboard from the first event `window` gets, which
/// is before it has focus. GNOME tells a program what is on the clipboard when
/// focus comes to it from another program, and a listener made after that
/// hears nothing until the next time - so a first Add magnet, which made it
/// on its first read, came up empty. (KWin tells a late listener too.)
fn listen_to_clipboard(window: &slint::Window) {
    #[cfg(all(unix, not(target_os = "macos")))]
    if WAYLAND_CLIPBOARD.with_borrow(Option::is_none) && matches!(display_of(window), Display::Wayland(_)) {
        let _ = with_clipboard(window, |_| Ok(()));
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    let _ = window;
}

/// The later reads of [`prefill_magnets_soon`], `waits` apart.
fn read_magnets_again(weak: slint::Weak<AddMagnetDialog>, filled: SharedString, waits: &'static [u64]) {
    let Some((&wait, rest)) = waits.split_first() else {
        return;
    };
    slint::Timer::single_shot(std::time::Duration::from_millis(wait), move || {
        let Some(dialog) = weak.upgrade() else { return };
        if dialog.get_links() != filled {
            return; // typed in, or accepted
        }
        dialog.set_links(SharedString::new());
        let mut now = prefill_magnets(&dialog);
        if now.is_empty() {
            dialog.set_links(filled.clone());
            now = filled;
        }
        read_magnets_again(weak, now, rest);
    });
}

/// Fill the box from the clipboard's magnet links, if it has any; returns what
/// the box holds afterwards.
fn prefill_magnets(dialog: &AddMagnetDialog) -> SharedString {
    let copied = with_clipboard(dialog.window(), |clip| clip.get_contents())
        .inspect_err(|err| tracing::debug!("cannot read the clipboard: {err}"))
        .unwrap_or_default();
    let links = crate::ui::torrentfile::clipboard_magnets(&copied);
    // What the macOS run of .github/workflows/visual.yml looks for.
    tracing::debug!("add magnet: {} link(s) on the clipboard", links.len());
    if !links.is_empty() {
        dialog.set_links(links.join("\n").into());
    }
    dialog.get_links()
}

/// File > Add torrent: pick one or more `.torrent` files, then run them
/// through the Add dialog one at a time.
///
/// `rfd` gives the native picker Slint does not have. It blocks the event loop
/// while open, which is what a modal file dialog is supposed to do.
fn pick_and_queue_torrents(ui: &Rc<Ui>) {
    let tr = ui.tr.borrow();
    let picker = rfd::FileDialog::new()
        .add_filter(tr.i18n("torrent_file_s"), &["torrent"])
        .set_title(tr.i18n("add_torrent_s"));
    let Some(paths) = ask(picker, |p| p.pick_files()) else {
        return; // cancelled
    };

    tracing::info!(
        "add torrent(s): picker returned {} file(s): {:?}",
        paths.len(),
        paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>()
    );
    for path in paths {
        match std::fs::read(&path) {
            Ok(bytes) => ui.pending.borrow_mut().push(AddTorrentSource::TorrentFileBytes(bytes)),
            Err(err) => tracing::error!("cannot read {}: {err}", path.display()),
        }
    }
    show_next_pending(ui);
}

/// What an Add dialog row holds.
enum AddSource {
    /// A .torrent - read from a file, or rebuilt from a magnet's metadata
    /// once that arrived.
    Torrent(Vec<u8>, crate::ui::torrentfile::ParsedTorrent),
    /// A magnet whose metadata has not arrived (yet).
    Magnet(String),
}

/// One torrent in the Add dialog.
struct AddEntry {
    source: AddSource,
    /// The metadata fetch for a magnet still waiting.
    fetch: Option<tokio::task::AbortHandle>,
    /// The fetch gave up. The magnet can still be added: it goes on asking
    /// from the transfer list, where it can be seen.
    failed: bool,
}

impl Drop for AddEntry {
    /// A row the dialog has let go of - added, cancelled, closed - no longer
    /// needs anything fetched for it.
    fn drop(&mut self) {
        if let Some(fetch) = self.fetch.take() {
            fetch.abort();
        }
    }
}

impl AddEntry {
    fn name(&self) -> String {
        match &self.source {
            AddSource::Torrent(_, t) => t.name.clone(),
            AddSource::Magnet(uri) => session::magnet_label(uri),
        }
    }

    /// Unknown until the metadata is in - empty rather than a guess.
    fn size(&self) -> String {
        match &self.source {
            AddSource::Torrent(_, t) => utils::to_human_file_size(t.total_size),
            AddSource::Magnet(_) => String::new(),
        }
    }

    /// What stands in for the file list while there is none. Names the state
    /// by the list's own word for it, so the two cannot drift apart.
    fn files_note(&self, tr: &crate::ui::translator::Translator) -> String {
        if let AddSource::Torrent(..) = self.source {
            return String::new();
        }
        let later = tr.i18n1(
            "add_magnet_metadata_later",
            &tr.i18n("state_downloading_metadata"),
        );
        if self.failed {
            later
        } else {
            format!("{}\n\n{later}", tr.i18n("fetching_magnet_metadata"))
        }
    }

    /// Hand this row to the session, as a .torrent when there is one and as
    /// the link otherwise - which then waits in the list for its metadata.
    fn add(&self, ui: &Ui, params: AddParams) {
        match &self.source {
            AddSource::Torrent(bytes, _) => {
                ui.session
                    .add_torrent(AddTorrentSource::TorrentFileBytes(bytes.clone()), params);
            }
            AddSource::Magnet(uri) => {
                // No file list was ever shown, so none was chosen from.
                let params = AddParams { only_files: None, ..params };
                ui.session
                    .add_torrent(AddTorrentSource::MagnetUri(uri.clone()), params);
            }
        }
    }
}

/// The open Add dialog's state.
///
/// Reachable from `Ui` as well as from the dialog's callbacks, because the
/// refresh tick is where a magnet's metadata turns up and it has to be put in
/// front of the row it was fetched for.
///
/// Two pieces of state per torrent are held HERE and not in the model: which
/// files are unticked, and which folders are shut. The model used to own the
/// ticks, which worked only while every file had a row - fold a folder and the
/// files inside it would vanish from the list Add reads.
struct AddBatch {
    dialog: slint::Weak<AddTorrentDialog>,
    entries: RefCell<Vec<AddEntry>>,
    excluded: Vec<RefCell<HashSet<usize>>>,
    /// Files set to High or Maximum, by index. Skip is `excluded` - the tick
    /// and the priority are one setting - and Normal is not storing one.
    levels: Vec<RefCell<HashMap<usize, i64>>>,
    /// The four level names, translated once for the life of the dialog.
    level_names: [SharedString; 4],
    shut: Vec<RefCell<HashSet<String>>>,
    /// One file model per torrent, kept for the life of the dialog so ticking
    /// files in one, looking at another and coming back keeps the first one's
    /// choices.
    file_models: Vec<Rc<VecModel<FileEntryRow>>>,
    queue: Rc<VecModel<QueueRow>>,
}

impl AddBatch {
    /// Draw one torrent's list from the state above. Called for every change -
    /// a tick, a fold, metadata arriving - rather than patching rows in place:
    /// a torrent's file list is hundreds of rows at the outside, and a full
    /// rebuild cannot leave the picture disagreeing with the state behind it.
    fn redraw(&self, i: usize) {
        let entries = self.entries.borrow();
        let (Some(entry), Some(model)) = (entries.get(i), self.file_models.get(i)) else {
            return;
        };
        let AddSource::Torrent(_, t) = &entry.source else {
            model.set_vec(Vec::new());
            return;
        };
        // Padding files are dropped before the tree is built, so a row's
        // position here is NOT its index in the torrent - that is why
        // ParsedFile carries the index and this maps through `shown`.
        let shown: Vec<&crate::ui::torrentfile::ParsedFile> =
            t.files.iter().filter(|f| !f.padding).collect();
        let out = self.excluded[i].borrow();
        let levels = self.levels[i].borrow();
        let level_of = |index: usize| {
            if out.contains(&index) {
                session::PRIORITY_SKIP
            } else {
                levels.get(&index).copied().unwrap_or(session::PRIORITY_NORMAL)
            }
        };
        let folded = self.shut[i].borrow();
        // Every folder holding an unticked file, and every folder holding a
        // ticked one, at any depth. In the first only: unticked. In the second
        // only: ticked. In both: partly, drawn as a box with a dash - and
        // ticking it takes the whole folder back.
        let (mut off, mut on) = (HashSet::new(), HashSet::new());
        // Each folder's level when all its files share one, None when they
        // differ - a folder shows a level only when it has a single one.
        let mut folder_level: HashMap<String, Option<i64>> = HashMap::new();
        for f in &shown {
            let set = if out.contains(&f.index) { &mut off } else { &mut on };
            let parts: Vec<&str> = f.path.split(['/', '\\']).collect();
            for d in 1..parts.len() {
                set.insert(parts[..d].join("/"));
                let level = level_of(f.index);
                folder_level
                    .entry(parts[..d].join("/"))
                    .and_modify(|l| if *l != Some(level) { *l = None })
                    .or_insert(Some(level));
            }
        }
        let name_of = |level: i64| self.level_names[level.clamp(0, 3) as usize].clone();
        // The details tab's row type; progress and priority stay at their
        // defaults, which this dialog never draws.
        let rows: Vec<FileEntryRow> = prune(file_tree(shown.iter().map(|f| f.path.as_str())), &folded)
            .into_iter()
            .map(|row| match row.index {
                Some(at) => FileEntryRow {
                    index: shown[at].index as i32,
                    depth: row.depth as i32,
                    name: row.name.into(),
                    size: utils::to_human_file_size(shown[at].size as i64).into(),
                    included: !out.contains(&shown[at].index),
                    priority: level_of(shown[at].index) as i32,
                    priority_name: name_of(level_of(shown[at].index)),
                    guides: row.guides as i32,
                    last: row.last,
                    kind: file_kind(row.name) as i32,
                    ..Default::default()
                },
                None => FileEntryRow {
                    index: -1,
                    depth: row.depth as i32,
                    name: row.name.into(),
                    included: !off.contains(&row.path),
                    partial: off.contains(&row.path) && on.contains(&row.path),
                    priority: folder_level.get(&row.path).copied().flatten().map_or(-1, |l| l as i32),
                    priority_name: folder_level
                        .get(&row.path)
                        .copied()
                        .flatten()
                        .map(name_of)
                        .unwrap_or_default(),
                    expanded: !folded.contains(&row.path),
                    guides: row.guides as i32,
                    last: row.last,
                    path: row.path.into(),
                    ..Default::default()
                },
            })
            .collect();
        model.set_vec(rows);
    }

    /// Selecting a torrent swaps which model the file list is bound to, and
    /// repoints the name/size above it.
    fn select(&self, ui: &Ui, index: i32) {
        let (Some(d), Ok(i)) = (self.dialog.upgrade(), usize::try_from(index)) else {
            return;
        };
        let entries = self.entries.borrow();
        let Some(entry) = entries.get(i) else { return };
        d.set_selected_torrent(index);
        d.set_torrent_name(entry.name().into());
        d.set_torrent_size(entry.size().into());
        d.set_files(ModelRc::from(self.file_models[i].clone()));
        d.set_files_note(entry.files_note(&ui.tr.borrow()).into());
    }

    /// A magnet's metadata came back - or will not. Either way the row stops
    /// saying it is asking; with metadata it becomes a torrent like any other,
    /// files and all, and without it it can still be added as it is.
    fn metadata_arrived(&self, ui: &Ui, outcome: session::MagnetOutcome) {
        let (uri, bytes) = match outcome {
            session::MagnetOutcome::Resolved { uri, bytes } => (uri, Some(bytes)),
            session::MagnetOutcome::Failed { uri } => (uri, None),
        };
        let i = {
            let mut entries = self.entries.borrow_mut();
            let Some(i) = entries
                .iter()
                .position(|e| matches!(&e.source, AddSource::Magnet(m) if *m == uri))
            else {
                return; // for a row that has since gone
            };
            let entry = &mut entries[i];
            // Finished, so nothing to abort - dropping the handle leaves it be.
            entry.fetch = None;
            match bytes.map(|b| (crate::ui::torrentfile::parse(&b), b)) {
                Some((Ok(parsed), b)) => {
                    tracing::info!("add dialog: metadata arrived for {}", parsed.name);
                    entry.source = AddSource::Torrent(b, parsed);
                }
                Some((Err(err), _)) => {
                    tracing::warn!("add dialog: magnet metadata would not parse: {err}");
                    entry.failed = true;
                }
                None => entry.failed = true,
            }
            self.queue.set_row_data(
                i,
                QueueRow {
                    name: entry.name().into(),
                    size: entry.size().into(),
                },
            );
            i
        };
        self.redraw(i);
        if let Some(d) = self.dialog.upgrade()
            && usize::try_from(d.get_selected_torrent()) == Ok(i)
        {
            self.select(ui, d.get_selected_torrent());
        }
    }
}

/// Show the Add-torrent dialog for everything sitting in `pending`.
///
/// One dialog for the whole batch, not one per file: selecting eight torrents
/// used to mean eight dialogs in a row, with no way to look at the seventh
/// before committing to the first. The queue column lists them all and the
/// file list follows whichever is selected, so every torrent can be inspected
/// and have files ticked off before a single Add.
///
/// Save path and start-immediately are batch-wide - they are the settings
/// people want applied uniformly. File selection stays per torrent, which is
/// why each gets its own model rather than one shared list.
///
/// Magnets are in the batch from the start, with their metadata fetched while
/// the dialog is up. Add does not wait for it: see [`add_magnets`].
fn show_next_pending(ui: &Rc<Ui>) {
    if ui.torrent_dialog.borrow().is_some() {
        return; // already showing a batch; these wait in `pending`
    }

    let queued: Vec<AddTorrentSource> = std::mem::take(&mut ui.pending.borrow_mut());
    if queued.is_empty() {
        return;
    }

    // Parse first, then build the dialog: a batch of unreadable files should
    // produce one error each and no empty dialog at the end of it.
    let mut entries: Vec<AddEntry> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    for item in queued {
        let source = match item {
            AddTorrentSource::MagnetUri(uri) => AddSource::Magnet(uri),
            AddTorrentSource::TorrentFileBytes(bytes) => match crate::ui::torrentfile::parse(&bytes) {
                Ok(p) => AddSource::Torrent(bytes, p),
                // One bad file does not strand the rest of the batch.
                Err(err) => {
                    tracing::error!("{err}");
                    // Deduplicated: picking five v2 torrents is one problem,
                    // not five, and the same sentence five times reads as a
                    // stutter.
                    if !failures.contains(&err) {
                        failures.push(err);
                    }
                    continue;
                }
            },
        };
        entries.push(AddEntry {
            source,
            fetch: None,
            failed: false,
        });
    }

    // Said out loud, not just logged. A file that cannot be parsed never
    // reaches a dialog, so without this the whole interaction was: pick a
    // torrent, watch nothing happen.
    if !failures.is_empty()
        && let Some(window) = ui.main.borrow().as_ref().and_then(|w| w.upgrade())
    {
        let headline = ui.tr.borrow().i18n("add_torrent_failed");
        toast(&window, &format!("{headline}\n{}", failures.join("\n")), true);
    }

    if entries.is_empty() {
        return;
    }

    // Preferences > "Skip 'Add torrent' dialog". Until this existed the
    // checkbox was written to the database and never read back, so ticking it
    // did nothing whatsoever.
    //
    // Everything goes in with the session defaults: default save path, started,
    // every file wanted. Choosing otherwise is exactly what the dialog is for,
    // and the setting says not to show it.
    if ui.cfg.get_bool("skip_add_torrent_dialog") {
        tracing::info!("adding {} torrent(s) without the dialog", entries.len());
        for entry in &entries {
            entry.add(ui, AddParams { start_torrent: true, ..Default::default() });
        }
        return;
    }

    tracing::info!(
        "add dialog: {} torrent(s) in this batch: {:?}",
        entries.len(),
        entries.iter().map(AddEntry::name).collect::<Vec<_>>()
    );

    // Brought to the front with the token of the launch that asked for it -
    // the file manager's or browser's - see modal::activate_next.
    modal::activate_next(crate::ipc::take_activation());
    let dialog = AddTorrentDialog::new();
    modal::activate_next(None);
    let Ok(dialog) = dialog.inspect_err(|err| tracing::error!("cannot create the add-torrent dialog: {err}")) else {
        return;
    };

    // The magnets start asking now. Whatever comes back is routed to its row
    // by `poll_magnets`.
    for entry in &mut entries {
        if let AddSource::Magnet(uri) = &entry.source {
            tracing::info!("add dialog: fetching magnet metadata");
            entry.fetch = Some(ui.session.resolve_magnet(uri.clone(), ui.magnet_slot.clone()));
        }
    }

    let queue = Rc::new(VecModel::from(
        entries
            .iter()
            .map(|e| QueueRow {
                name: e.name().into(),
                size: e.size().into(),
            })
            .collect::<Vec<_>>(),
    ));
    dialog.set_queue(ModelRc::from(queue.clone()));
    dialog.set_save_path(
        ui.cfg
            .get_string("default_save_path")
            .unwrap_or_default()
            .into(),
    );

    let batch = Rc::new(AddBatch {
        dialog: dialog.as_weak(),
        excluded: entries.iter().map(|_| RefCell::new(HashSet::new())).collect(),
        levels: entries.iter().map(|_| RefCell::new(HashMap::new())).collect(),
        level_names: {
            let tr = ui.tr.borrow();
            [0, 1, 2, 3].map(|l| ui_string(&tr, priority_key(l)))
        },
        shut: entries.iter().map(|_| RefCell::new(HashSet::new())).collect(),
        file_models: entries.iter().map(|_| Rc::new(VecModel::default())).collect(),
        entries: RefCell::new(entries),
        queue,
    });
    for i in 0..batch.file_models.len() {
        batch.redraw(i);
    }
    *ui.add_batch.borrow_mut() = Some(batch.clone());

    batch.select(ui, 0);
    {
        let (b, u) = (batch.clone(), ui.clone());
        dialog.on_select_torrent(move |index| b.select(&u, index));
    }

    // The queue column's width, kept across adds. Range-checked on the way in
    // for the same reason the panel splitters are: a stored value that no
    // longer fits the dialog would leave nothing to grab.
    if let Some(w) = saved_len(&ui.cfg, "ui.add_queue_width", 120.0..=1200.0) {
        dialog.set_queue_width(w);
    }
    {
        let u = ui.clone();
        dialog.on_queue_width_changed(move |w| {
            u.cfg.set_persistent("ui.add_queue_width", &w.to_string());
        });
    }

    {
        let (weak, b) = (dialog.as_weak(), batch.clone());
        dialog.on_toggle_file(move |index| {
            let Some(d) = weak.upgrade() else { return };
            let (Ok(sel), Ok(index)) = (
                usize::try_from(d.get_selected_torrent()),
                usize::try_from(index),
            ) else {
                return;
            };
            let Some(out) = b.excluded.get(sel) else { return };
            toggle(&mut out.borrow_mut(), index);
            b.redraw(sel);
        });
    }

    {
        let (weak, b) = (dialog.as_weak(), batch.clone());
        dialog.on_toggle_folder(move |path| {
            let Some(d) = weak.upgrade() else { return };
            let Ok(sel) = usize::try_from(d.get_selected_torrent()) else {
                return;
            };
            let Some(folded) = b.shut.get(sel) else { return };
            toggle(&mut folded.borrow_mut(), path.to_string());
            b.redraw(sel);
        });
    }

    {
        let (weak, b) = (dialog.as_weak(), batch.clone());
        dialog.on_include_files(move |folder, on| {
            let Some(d) = weak.upgrade() else { return };
            let Ok(sel) = usize::try_from(d.get_selected_torrent()) else {
                return;
            };
            {
                let entries = b.entries.borrow();
                let (Some(AddEntry { source: AddSource::Torrent(_, t), .. }), Some(out)) =
                    (entries.get(sel), b.excluded.get(sel))
                else {
                    return;
                };
                let mut out = out.borrow_mut();
                // Padding files never get a row, so they stay out of `excluded`.
                for f in t.files.iter().filter(|f| !f.padding && in_folder(&f.path, &folder)) {
                    if on {
                        out.remove(&f.index);
                    } else {
                        out.insert(f.index);
                    }
                }
            }
            b.redraw(sel);
        });
    }

    {
        let (weak, b) = (dialog.as_weak(), batch.clone());
        dialog.on_set_priority(move |index, folder, level| {
            let Some(d) = weak.upgrade() else { return };
            let Ok(sel) = usize::try_from(d.get_selected_torrent()) else {
                return;
            };
            {
                let entries = b.entries.borrow();
                let (Some(AddEntry { source: AddSource::Torrent(_, t), .. }), Some(out), Some(levels)) =
                    (entries.get(sel), b.excluded.get(sel), b.levels.get(sel))
                else {
                    return;
                };
                let (mut out, mut levels) = (out.borrow_mut(), levels.borrow_mut());
                let level = i64::from(level);
                // One file, or every file under the folder that was clicked.
                for f in t.files.iter().filter(|f| {
                    !f.padding
                        && (usize::try_from(index) == Ok(f.index)
                            || (index < 0 && in_folder(&f.path, &folder)))
                }) {
                    if level == session::PRIORITY_SKIP {
                        out.insert(f.index);
                    } else {
                        out.remove(&f.index);
                    }
                    if level > session::PRIORITY_NORMAL {
                        levels.insert(f.index, level);
                    } else {
                        levels.remove(&f.index);
                    }
                }
            }
            b.redraw(sel);
        });
    }

    dialog.on_browse(browse(&dialog, ui, "save_torrent_to", AddTorrentDialog::set_save_path));

    // `changed save-path` does not fire for the value set above, before the
    // handler existed - so the first figure is filled in by hand.
    dialog.set_free_space(free_space_text(ui, &dialog.get_save_path()).into());
    {
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_save_path_changed(move |path| {
            if let Some(d) = weak.upgrade() {
                d.set_free_space(free_space_text(&u, &path).into());
            }
        });
    }

    {
        let (weak, u, b) = (dialog.as_weak(), ui.clone(), batch.clone());
        dialog.on_accepted(move || {
            let Some(d) = weak.upgrade() else { return };

            let save_path = d.get_save_path().to_string();
            let save_path = (!save_path.trim().is_empty()).then_some(save_path);
            let start = d.get_start_torrent();
            let top_of_queue = d.get_top_of_queue();
            let stop_condition = match d.get_stop_condition() {
                1 => session::StopCondition::MetadataReceived,
                2 => session::StopCondition::FilesChecked,
                _ => session::StopCondition::None,
            };
            let entries = b.entries.borrow();
            tracing::info!(
                "add dialog: adding {} torrent(s): {:?}",
                entries.len(),
                entries.iter().map(AddEntry::name).collect::<Vec<_>>()
            );

            for (i, entry) in entries.iter().enumerate() {
                // Read off the torrent's own files rather than off the rows: a
                // shut folder has no rows, and a file nobody can see is still a
                // file the user left ticked. A magnet still without metadata
                // has no files, and takes all of them.
                //
                // None means "everything", which is not the same as an explicit
                // list of all of them - keep the distinction the session
                // expects. `excluded` only ever holds indices of files the
                // list shows, so it is empty exactly when nothing is unticked.
                let only_files = match &entry.source {
                    AddSource::Torrent(_, t) => {
                        let out = b.excluded[i].borrow();
                        (!out.is_empty()).then(|| {
                            t.files
                                .iter()
                                .filter(|f| !f.padding && !out.contains(&f.index))
                                .map(|f| f.index)
                                .collect()
                        })
                    }
                    AddSource::Magnet(_) => None,
                };
                // Every level other than Normal, skipped files included, so
                // the Files tab and a later priority change start from what
                // was picked here (see AddParams::file_priorities).
                let mut file_priorities = b.levels[i].borrow().clone();
                file_priorities.extend(b.excluded[i].borrow().iter().map(|&f| (f, session::PRIORITY_SKIP)));

                entry.add(
                    &u,
                    AddParams {
                        save_path: save_path.clone(),
                        start_torrent: start,
                        only_files,
                        file_priorities,
                        top_of_queue,
                        stop_condition,
                        ..Default::default()
                    },
                );
            }
            drop(entries);
            close_add_dialog(&u, &d);
        });
    }

    {
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_cancelled(move || {
            if let Some(d) = weak.upgrade() {
                close_add_dialog(&u, &d);
            }
        });
    }

    present(ui, &ui.torrent_dialog, dialog);
}

/// "Free on disk: 120 GB" for where an add would save - the default save path
/// when the field is empty - or nothing when the volume cannot be asked.
fn free_space_text(ui: &Ui, path: &str) -> String {
    let path = match path.trim() {
        "" => session::default_save_path(&ui.cfg),
        p => std::path::PathBuf::from(p),
    };
    utils::disk_space(&path)
        .map(|(free, _)| {
            ui.tr
                .borrow()
                .i18n1("free_space_on_disk", &utils::to_human_file_size(free as i64))
        })
        .unwrap_or_default()
}

/// Close the Add dialog and let go of its batch.
fn close_add_dialog(ui: &Rc<Ui>, d: &AddTorrentDialog) {
    dismiss(ui, d);
    *ui.torrent_dialog.borrow_mut() = None;
    ui.add_batch.borrow_mut().take();
    // Anything dropped in while the dialog was open gets its own batch.
    show_next_pending(ui);
}

// The combo boxes list these in the order of the stored values in cli.rs, so
// an index means the same thing going in as coming out.
use crate::cli::{CLOSE_ACTIONS, SHARE_ACTIONS, THEMES, TLS_MODES};

/// The name a combo box's selected index stands for, or the first name when the
/// index is outside the list.
///
/// Slint reports -1 for "nothing selected", and a combo box rebuilt while the
/// dialog is open can momentarily report an index past the end - so both ends
/// need an answer, and the first entry is the default in all three lists that
/// use this.
fn pick<'a>(names: &[&'a str], index: i32) -> &'a str {
    usize::try_from(index)
        .ok()
        .and_then(|i| names.get(i))
        .unwrap_or(&names[0])
}

/// The index of a stored name in its list, or the first entry's.
fn position(names: &[&str], value: Option<&str>) -> i32 {
    value.and_then(|v| names.iter().position(|n| *n == v)).unwrap_or(0) as i32
}

/// Bump one component's `L.revision`, which re-evaluates every caption bound
/// through `L.s(L.revision, ...)` in it.
///
/// The companion to `wire_translations`, and needed for the same reason:
/// globals are per top-level component, so each window carries its own
/// `revision` and re-translates only when its own is bumped.
fn bump_translations<T>(component: &T)
where
    T: slint::ComponentHandle,
    for<'a> L<'a>: slint::Global<'a, T>,
{
    let l = component.global::<L>();
    l.set_revision(l.get_revision().wrapping_add(1));
}

/// Reload the translator and repaint every caption in the new language.
///
/// The alternative the Win32 build uses is to ask for a restart
/// (`prompt_restart` in lang/*.json). Doing it live is nicer and costs one
/// property: every `L.s(L.revision, ...)` binding reads `revision`, so bumping
/// it re-evaluates all of them.
///
/// Every live window is refreshed, not only the main one. Dialogs are hidden
/// rather than dropped when dismissed, so a dialog that had already been
/// opened once kept its old captions for the rest of the run - the Preferences
/// window that triggered the change most visibly of all.
fn apply_language(window: &MainWindow, ui: &Rc<Ui>) {
    let locale = ui
        .cfg
        .get_string("locale_name")
        .unwrap_or_else(|| String::from(crate::DEFAULT_LOCALE));
    if ui.tr.borrow().get_locale() == locale {
        return;
    }

    *ui.tr.borrow_mut() = Translator::load(&ui.env.get_lang_path(), &locale);

    // Column captions are computed in Rust rather than bound in markup, so
    // they do not come along with the revision bump.
    // Re-read on a language change too: the captions change, so a column
    // may need to grow - but a width the user chose is still theirs.
    apply_columns(window, ui);

    bump_translations(window);

    // Every window carries its own `L`, and a stale one never re-translates.
    // A dialog is dropped once closed, so the next open is already in the new
    // language; this is for the ones still on screen when the change lands,
    // and for the tray menu, which lives as long as the app does.
    for_each_dialog!(ui, |slot| if let Some(c) = slot.borrow().as_ref() {
        bump_translations(c);
    });

    // The tray is not a ComponentHandle - it reaches its global directly.
    if let Some(tray) = ui.tray.borrow().as_ref() {
        let l = tray.global::<L>();
        l.set_revision(l.get_revision().wrapping_add(1));
    }

    searchwindow::retranslate();

    // Plugin windows are held by their own module, keyed by plugin name, so
    // they are not in the dialog list. Re-handing it the lookup bumps them.
    pluginwindow::set_translator({
        let u = ui.clone();
        Rc::new(move |key: &str| ui_string(&u.tr.borrow(), key))
    });

    // Preferences also holds lists whose labels are built in Rust rather than
    // bound through `L` - the theme, close-action, proxy-type and TLS-mode
    // dropdowns - and a revision bump does not reach those. Reloading is safe
    // here: this runs only when the stored locale actually changed, which
    // happens after Ok has already written the values away.
    if let Some(d) = ui.prefs_dialog.borrow().as_ref() {
        load_preferences(d, ui);
    }
}

/// Why the current web-interface settings would be refused at startup, or an
/// empty string when they are fine.
///
/// These are the same three rules `webui::spawn` enforces. Checking them here
/// is not duplication for its own sake: without it, Ok looks like it worked
/// and the interface simply never appears.
fn web_warning(d: &PreferencesDialog, tr: &Translator, password_set: bool) -> String {
    if !d.get_web_enabled() {
        return String::new();
    }
    if !password_set && d.get_web_password().is_empty() {
        return tr.i18n("web_needs_password");
    }
    let bind = d.get_web_bind();
    let loopback = bind.is_empty() || bind == "127.0.0.1" || bind == "::1" || bind == "localhost";
    let tls = pick(TLS_MODES, d.get_web_tls_index());
    if tls == "off" && !loopback {
        return tr.i18n("web_needs_tls");
    }
    if tls == "custom" && (d.get_web_cert_path().is_empty() || d.get_web_key_path().is_empty())
    {
        return tr.i18n("web_needs_cert");
    }
    String::new()
}

/// The Web interface tab: the same settings `--set web-*` exposes, plus the
/// password, which the CLI can only take through a prompt.
/// Show lockout `Limits` in the three Advanced fields.
///
/// Shared by the initial load and the Reset button so the two cannot disagree
/// about which field holds which knob.
fn put_advanced(dialog: &PreferencesDialog, adv: &crate::webui::Limits) {
    dialog.set_web_auth_max_failures(adv.max_failures.to_string().into());
    dialog.set_web_auth_window(adv.window.as_secs().to_string().into());
    dialog.set_web_auth_block(adv.block.as_secs().to_string().into());
}

fn wire_web(dialog: &PreferencesDialog, ui: &Rc<Ui>) {
    let cfg = &ui.cfg;
    // The server's defaults for anything not stored. What IS stored is shown
    // as it is, even where the server would not take it - an empty address
    // stays empty here rather than turning into the loopback it means.
    let web = crate::webui::WebConfig::load(cfg);

    dialog.set_web_enabled(web.enabled);
    dialog.set_web_bind(cfg.get_string("webui.bind_address").unwrap_or(web.bind_address).into());
    dialog.set_web_port(cfg.get_int("webui.port").unwrap_or(web.port.into()).to_string().into());
    dialog.set_web_username(cfg.get_string("webui.username").unwrap_or(web.username).into());
    // The stored value is an Argon2 hash and cannot be shown; the field starts
    // empty and only says whether one exists.
    dialog.set_web_password_set(!web.password_hash.is_empty());
    dialog.set_web_password(SharedString::new());

    dialog.set_web_tls_modes(strings(ui, &["tls_self_signed", "tls_custom", "tls_off"]));
    dialog.set_web_tls_index(match web.tls {
        crate::webui::TlsMode::SelfSigned => 0,
        crate::webui::TlsMode::Custom { .. } => 1,
        crate::webui::TlsMode::Off => 2,
    });
    dialog.set_web_cert_path(cfg.get_string("webui.tls_cert_path").unwrap_or_default().into());
    dialog.set_web_key_path(cfg.get_string("webui.tls_key_path").unwrap_or_default().into());
    dialog.set_web_qbittorrent_api(web.qbittorrent_api);

    // Shown through Limits::load rather than read raw, so the fields display
    // the value the server will actually use - a clamped or missing setting
    // would otherwise show one number here and behave as another.
    put_advanced(dialog, &crate::webui::Limits::load(cfg));

    // Reset puts the defaults in the fields only; OK still does the writing,
    // so it is undoable with Cancel like every other edit here.
    {
        let weak = dialog.as_weak();
        dialog.on_web_advanced_reset(move || {
            if let Some(d) = weak.upgrade() {
                put_advanced(&d, &crate::webui::Limits::default());
            }
        });
    }

    let refresh = {
        let (weak, u) = (dialog.as_weak(), ui.clone());
        move || {
            if let Some(d) = weak.upgrade() {
                let warning = web_warning(&d, &u.tr.borrow(), d.get_web_password_set());
                d.set_web_warning(warning.into());
            }
        }
    };
    refresh();
    dialog.on_web_changed(refresh);

    {
        let (status, ok) = web_status(ui);
        dialog.set_web_status(status.into());
        dialog.set_web_status_ok(ok);
    }

    dialog.on_browse_web_cert(browse_file(
        dialog,
        ui,
        "pem_certificate",
        &["pem", "crt", "cer"],
        |d, path| {
            d.set_web_cert_path(path);
            d.invoke_web_changed();
        },
    ));
    dialog.on_browse_web_key(browse_file(dialog, ui, "pem_private_key", &["pem", "key"], |d, path| {
        d.set_web_key_path(path);
        d.invoke_web_changed();
    }));
}

/// Describe what the web interface is currently doing, for the status line.
fn web_status(ui: &Rc<Ui>) -> (String, bool) {
    if ui.web.borrow().is_none() {
        return (ui.tr.borrow().i18n("web_not_running"), false);
    }
    let web = crate::webui::WebConfig::load(&ui.cfg);
    let scheme = if web.tls == crate::webui::TlsMode::Off { "http" } else { "https" };
    let url = format!("{scheme}://{}:{}", web.bind_address, web.port);
    (
        ui.tr.borrow().i18n1("web_listening_on", &url),
        true,
    )
}

/// Index of the Web interface tab, in the order they are declared.
const WEB_TAB: i32 = 4;

/// Stop the web interface and start it again from the settings just saved.
///
/// The server is otherwise only spawned at startup, which meant pressing Ok
/// appeared to do nothing at all.
///
/// Returns false when it was asked for and could not start. The caller keeps
/// the dialog open in that case: the reason is written to the status line on
/// the Web interface tab, and dismissing on the way out used to close the
/// dialog over the top of it. Enabling the interface with no password set is
/// the common way in, and it looked exactly like Ok doing nothing at all.
fn apply_web(d: &PreferencesDialog, ui: &Rc<Ui>) -> bool {
    let current = ui.web.borrow_mut().take();
    match crate::webui::restart(
        current,
        ui.session.clone(),
        ui.cfg.clone(),
        ui.env.clone(),
        ui.geoip.clone(),
    ) {
        Ok(handle) => {
            *ui.web.borrow_mut() = handle;
            let (status, ok) = web_status(ui);
            d.set_web_status(status.into());
            d.set_web_status_ok(ok);
            true
        }
        Err(err) => {
            // The three rules the tab already warns about end up here too if
            // someone saves anyway - show the server's own words.
            tracing::error!("web interface did not restart: {err:#}");
            d.set_web_status(format!("{err:#}").into());
            d.set_web_status_ok(false);
            // Bring the tab forward: Ok can be pressed from any of them, and
            // an error nobody is looking at is the bug this fixes.
            d.set_current_tab(WEB_TAB);
            false
        }
    }
}

/// Write the Web interface tab back. Called from `save_preferences`.
fn save_web(d: &PreferencesDialog, ui: &Rc<Ui>) {
    let cfg = &ui.cfg;
    cfg.set("webui.enabled", &d.get_web_enabled());
    cfg.set("webui.bind_address", &d.get_web_bind().to_string());
    if let Ok(port) = d.get_web_port().trim().parse::<i64>()
        && (1..=65535).contains(&port)
    {
        cfg.set("webui.port", &port);
    }
    cfg.set("webui.username", &d.get_web_username().to_string());
    cfg.set(
        "webui.tls_mode",
        &pick(TLS_MODES, d.get_web_tls_index()),
    );
    cfg.set("webui.tls_cert_path", &d.get_web_cert_path().to_string());
    cfg.set("webui.tls_key_path", &d.get_web_key_path().to_string());
    cfg.set("webui.qbittorrent_api", &d.get_web_qbittorrent_api());

    // Advanced tab. Only well-formed numbers are stored; a blank or garbled
    // field leaves the existing setting alone rather than resetting it. The
    // ranges are Limits::load's business - it clamps on the way out too, so
    // a value edited into the database by hand is bounded the same way.
    set_num(cfg, "webui.auth_max_failures", &d.get_web_auth_max_failures());
    set_num(cfg, "webui.auth_window", &d.get_web_auth_window());
    set_num(cfg, "webui.auth_block", &d.get_web_auth_block());

    // Empty means "keep the stored hash". Anything else is hashed here - the
    // password itself is never written to the database.
    let password = d.get_web_password();
    if !password.is_empty() {
        match crate::webui::Credentials::hash_password(password.as_str()) {
            Ok(hash) => cfg.set("webui.password_hash", &hash),
            Err(err) => tracing::error!("could not hash the web interface password: {err}"),
        }
    }
}

/// Refill the Labels & filters lists from the database.
///
/// Called after every save and delete rather than mutating the models: the
/// list shows names, and every edit reads the row back from the database by
/// its index, so the two must not drift apart.
fn reload_rules(d: &PreferencesDialog, ui: &Rc<Ui>) {
    let names = |names: Vec<SharedString>| ModelRc::new(VecModel::from(names));
    d.set_labels(names(ui.cfg.get_labels().into_iter().map(|l| l.name.into()).collect()));
    d.set_filters(names(ui.cfg.get_filters().into_iter().map(|f| f.name.into()).collect()));
}

/// Clear the label editor back to "new label".
fn clear_label_editor(d: &PreferencesDialog) {
    d.set_label_index(-1);
    d.set_edit_label_name(SharedString::new());
    d.set_edit_label_path(SharedString::new());
}

/// Clear the filter editor back to "new filter".
fn clear_filter_editor(d: &PreferencesDialog) {
    d.set_filter_index(-1);
    d.set_edit_filter_name(SharedString::new());
    d.set_edit_filter_rule(SharedString::new());
    d.set_filter_valid(true);
}

/// The Labels & filters tab: two list-plus-editor panes over the label and
/// filter tables.
///
/// Unlike the rest of Preferences these write straight through rather than
/// waiting for Ok. A list with its own Save and Delete buttons that then did
/// nothing until a second, different button was pressed would be a trap - and
/// the torrent context menu reads labels live.
fn wire_rules(dialog: &PreferencesDialog, ui: &Rc<Ui>) {
    reload_rules(dialog, ui);

    {
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_pick_label(move |index| {
            let Some(d) = weak.upgrade() else { return };
            let labels = u.cfg.get_labels();
            let Some(label) = usize::try_from(index).ok().and_then(|i| labels.get(i)) else {
                return;
            };
            d.set_label_index(index);
            d.set_edit_label_name(label.name.as_str().into());
            d.set_edit_label_path(label.save_path.as_str().into());
        });
    }
    {
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_save_label(move || {
            let Some(d) = weak.upgrade() else { return };
            let labels = u.cfg.get_labels();
            let existing = usize::try_from(d.get_label_index())
                .ok()
                .and_then(|i| labels.get(i));
            let path = d.get_edit_label_path().to_string();
            let label = crate::core::configuration::Label {
                // -1 inserts; anything else updates that row.
                id: existing.map_or(-1, |l| l.id),
                name: d.get_edit_label_name().to_string(),
                // A save path only counts when there is one, which is what the
                // enabled flag means to the rest of the code.
                save_path_enabled: !path.trim().is_empty(),
                save_path: path,
                ..existing.cloned().unwrap_or_default()
            };
            u.cfg.upsert_label(&label);
            reload_rules(&d, &u);
            clear_label_editor(&d);
        });
    }
    {
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_delete_label(move || {
            let Some(d) = weak.upgrade() else { return };
            let labels = u.cfg.get_labels();
            if let Some(label) = usize::try_from(d.get_label_index())
                .ok()
                .and_then(|i| labels.get(i))
            {
                // delete_label also clears the label off any torrent using it.
                u.cfg.delete_label(label.id);
            }
            reload_rules(&d, &u);
            clear_label_editor(&d);
        });
    }
    dialog.on_browse_label_path(browse(
        dialog,
        ui,
        "save_path",
        PreferencesDialog::set_edit_label_path,
    ));

    {
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_pick_filter(move |index| {
            let Some(d) = weak.upgrade() else { return };
            let filters = u.cfg.get_filters();
            let Some(filter) = usize::try_from(index).ok().and_then(|i| filters.get(i)) else {
                return;
            };
            d.set_filter_index(index);
            d.set_edit_filter_name(filter.name.as_str().into());
            d.set_edit_filter_rule(filter.filter.as_str().into());
            d.set_filter_valid(crate::ui::filters::TorrentFilter::parse(&filter.filter).is_ok());
        });
    }
    {
        let weak = dialog.as_weak();
        dialog.on_filter_rule_changed(move |text| {
            if let Some(d) = weak.upgrade() {
                // An empty box is "not written yet", not "wrong".
                let text = text.trim();
                d.set_filter_valid(
                    text.is_empty() || crate::ui::filters::TorrentFilter::parse(text).is_ok(),
                );
            }
        });
    }
    {
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_save_filter(move || {
            let Some(d) = weak.upgrade() else { return };
            let filters = u.cfg.get_filters();
            let existing = usize::try_from(d.get_filter_index())
                .ok()
                .and_then(|i| filters.get(i));
            let rule = d.get_edit_filter_rule().to_string();
            // Refuse rather than store something the list can never apply -
            // the button is disabled for this too, so this is the backstop.
            if crate::ui::filters::TorrentFilter::parse(&rule).is_err() {
                d.set_filter_valid(false);
                return;
            }
            u.cfg.upsert_filter(&crate::core::configuration::Filter {
                id: existing.map_or(-1, |f| f.id),
                name: d.get_edit_filter_name().to_string(),
                filter: rule,
            });
            reload_rules(&d, &u);
            clear_filter_editor(&d);
        });
    }
    {
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_delete_filter(move || {
            let Some(d) = weak.upgrade() else { return };
            let filters = u.cfg.get_filters();
            if let Some(filter) = usize::try_from(d.get_filter_index())
                .ok()
                .and_then(|i| filters.get(i))
            {
                u.cfg.delete_filter(filter.id);
            }
            reload_rules(&d, &u);
            clear_filter_editor(&d);
        });
    }
}

/// Tell a dialog how tall the screen will let it be, in logical pixels, and
/// move it up if it would still end below the usable part of the screen.
///
/// The work area is reported in physical pixels; a layout speaks logical ones,
/// and on a 200% display the two differ by a factor of two - using the raw
/// number would let the window grow to twice the screen. The scale factor is
/// only known once the window exists, so this runs after `show`.
///
/// The margin covers the title bar and borders, which sit outside the client
/// area this height applies to.
pub(super) fn clamp_to_screen<T>(window: &T)
where
    T: slint::ComponentHandle + 'static,
    for<'a> Screen<'a>: slint::Global<'a, T>,
{
    // Deferred by one turn of the event loop, and that is the whole point.
    //
    // `show()` does not realise the window synchronously: called straight
    // after it, `scale_factor()` still reports 1 and `position()` still
    // reports (0, 0). On a 200% display that made the limit twice the screen
    // height - so the clamp never engaged, the window grew past the bottom of
    // the monitor, and the ScrollView never scrolled because as far as the
    // window was concerned it fitted. One turn later both are real.
    let weak = window.as_weak();
    slint::Timer::single_shot(std::time::Duration::ZERO, move || {
        let Some(window) = weak.upgrade() else { return };

        // Pretend the screen is this many logical pixels tall. The clamp only
        // engages on a screen too short for the dialog, which is not a state a
        // development machine can usually be put into - without this the
        // branch ships untested.
        if let Ok(forced) = std::env::var("NANOTORRENT_SCREEN_LIMIT")
            && let Ok(h) = forced.parse::<f32>()
        {
            window.global::<Screen>().set_limit(h);
            return;
        }

        let scale = window.window().scale_factor();
        if !(scale.is_finite() && scale > 0.0) {
            return;
        }
        // The monitor this window is on, not the primary one: with two screens
        // the two are routinely different heights, and asking the wrong one is
        // how a dialog ends up taller than the screen showing it.
        let at = window.window().position();
        #[cfg(windows)]
        let area = crate::core::utils::work_area_at(at.x, at.y);
        #[cfg(target_os = "macos")]
        let area = mac_work_area(at.x, at.y, scale);
        // No work-area query here: the whole monitor, less a panel's worth.
        // ponytail: PANEL is a guess; a taller panel still covers the bottom
        // of a dialog that wants the whole screen.
        #[cfg(not(any(windows, target_os = "macos")))]
        let area = {
            use slint::winit_030::WinitWindowAccessor;
            const PANEL: f32 = 48.0;
            window
                .window()
                .with_winit_window(|w| {
                    w.current_monitor().map(|m| {
                        let (at, size) = (m.position(), m.size());
                        let bottom = at.y + size.height as i32 - (PANEL * scale) as i32;
                        (at.x, at.y, at.x + size.width as i32, bottom)
                    })
                })
                .flatten()
        };
        let Some((left, top, right, bottom)) = area else {
            return; // nothing to ask - leave it unclamped
        };

        const CHROME: f32 = 56.0;
        let usable = whole_limit((bottom - top) as f32 / scale - CHROME, scale);
        if !(usable.is_finite() && usable > 200.0) {
            return;
        }
        window.global::<Screen>().set_limit(usable);

        // Then all of it on the screen. The system opens a dialog where it
        // likes - Windows cascades it below and to the right of its owner,
        // macOS below the menu bar - so one as tall as the usable area ended
        // under the taskbar or the Dock, and on a 1024px screen the 900px
        // Preferences ran off the right edge; Ok and Cancel went with both.
        // Moved up and left just far enough. A Wayland compositor ignores
        // this, and places windows itself.
        // Both borders together, which the client size leaves out.
        const EDGES: f32 = 16.0;
        let size = window.window().size();
        let height = (size.height as f32 / scale).min(usable);
        let outer_h = ((height + CHROME) * scale).ceil() as i32;
        let outer_w = (size.width as f32 + EDGES * scale).ceil() as i32;
        let x = if at.x + outer_w > right { (right - outer_w).max(left) } else { at.x };
        let y = if at.y + outer_h > bottom { (bottom - outer_h).max(top) } else { at.y };
        if (x, y) != (at.x, at.y) {
            window.window().set_position(slint::PhysicalPosition::new(x, y));
        }
    });
}

/// The usable part of the screen showing `(x, y)` - without the menu bar and
/// the Dock - as its left, top, right and bottom edge in the physical pixels
/// winit places windows in: AppKit's points flipped against the main display,
/// times `scale`, which is how winit converts a window's frame.
#[cfg(target_os = "macos")]
fn mac_work_area(x: i32, y: i32, scale: f32) -> Option<(i32, i32, i32, i32)> {
    use objc2_app_kit::NSScreen;
    use objc2_foundation::NSRect;

    let mtm = objc2::MainThreadMarker::new()?;
    let screens = NSScreen::screens(mtm);
    if screens.count() == 0 {
        return None;
    }
    // Screen 0 is the one with the menu bar, which AppKit's y runs up from.
    let main_height = screens.objectAtIndex(0).frame().size.height;
    let flip = |r: NSRect| (main_height - r.origin.y - r.size.height, main_height - r.origin.y);
    let s = f64::from(scale);
    let (px, py) = (f64::from(x) / s, f64::from(y) / s);
    let on = (0..screens.count())
        .map(|i| screens.objectAtIndex(i))
        .find(|screen| {
            let frame = screen.frame();
            let (top, bottom) = flip(frame);
            px >= frame.origin.x && px < frame.origin.x + frame.size.width && py >= top && py < bottom
        })
        .unwrap_or_else(|| screens.objectAtIndex(0));
    let visible = on.visibleFrame();
    let (top, bottom) = flip(visible);
    let (left, right) = (visible.origin.x, visible.origin.x + visible.size.width);
    let px = |v: f64| (v * s).round() as i32;
    Some((px(left), px(top), px(right), px(bottom)))
}

/// The tallest whole logical height, at most `logical`, that rounds UP to its
/// physical size at `scale`.
///
/// Slint sizes a min == max window two ways: shrinking to round(h * scale),
/// growing to a whole logical h (`round_up_logical` in its winit backend).
/// Anything else and the two disagree by a pixel: at 140% on 1080px the limit
/// was 667.43, the window came out 935px instead of 934, Preferences lost Ok
/// and Cancel off the bottom, and after a tab switch resized it, it drew
/// nothing at all.
fn whole_limit(logical: f32, scale: f32) -> f32 {
    let sf = f64::from(scale);
    let mut h = logical.floor();
    while h > 200.0 && (f64::from(h) * sf).round() < f64::from(h) * sf {
        h -= 1.0;
    }
    h
}

/// Rebuild the Plugins list from disk.
///
/// Separate from `wire_plugins` because a callback may call this, and
/// registering a handler from inside that same handler is a panic in Slint
/// ("Callback Handler set while called") - which is exactly what Approve did
/// until it was split.
/// Plugin menu items as the window's model holds them.
fn menu_rows(items: Vec<crate::plugins::ui::MenuItem>) -> Vec<PluginFileMenuItem> {
    items
        .into_iter()
        .map(|m| PluginFileMenuItem {
            plugin: m.plugin.into(),
            title: m.title.into(),
            id: m.id.into(),
            label: m.label.into(),
        })
        .collect()
}

/// What a plugin asks for, as the Plugins tab shows it.
///
/// Descriptions, not tags: "remove" is not a decision anyone can make,
/// "Remove torrents and delete their files" is. A typo in the header is shown
/// rather than hidden: it means the script expects access it will not get.
fn permissions_text(tr: &crate::ui::translator::Translator, p: &crate::plugins::PluginInfo) -> String {
    let mut what: Vec<String> = p.requested.iter().map(|perm| tr.i18n(&perm.describe_key())).collect();
    what.extend(p.unknown.iter().map(|u| format!("? {u}")));
    what.join(", ")
}

fn refresh_plugins(d: &PreferencesDialog, ui: &Rc<Ui>) {
    let dir = crate::plugins::plugin_dir(&ui.env);
    let tr = ui.tr.borrow();
    let windows = crate::plugins::ui::windows();
    let rows: Vec<PluginRow> = crate::plugins::scan(&dir, &ui.cfg)
        .into_iter()
        .map(|p| {
            let window = windows.iter().find(|w| w.name == p.name);
            PluginRow {
                needs_approval: !p.granted,
                permissions: SharedString::from(permissions_text(&tr, &p)),
                // Asked of the running host, not of the file: a plugin only
                // says it needs configuring once it has loaded and said so, so
                // this is false for one that is ticked but awaiting approval.
                configurable: crate::plugins::ui::configurable(&p.name),
                // Both from the running host for the same reason: a plugin
                // that has not loaded has declared neither.
                has_window: window.is_some(),
                icon: SharedString::from(
                    window.map(|w| w.icon.clone()).unwrap_or_default(),
                ),
                name: SharedString::from(p.name),
                enabled: p.enabled,
                error: SharedString::from(p.error.unwrap_or_default()),
                version: SharedString::from(p.version.unwrap_or_default()),
                replaced: p.replaced,
                shipped: SharedString::from(
                    p.shipped.map(|v| tr.i18n1("plugins_shipped_newer", &v)).unwrap_or_default(),
                ),
            }
        })
        .collect();
    drop(tr);
    d.set_plugins(ModelRc::from(Rc::new(VecModel::from(rows))));
    d.set_plugins_enabled(ui.cfg.get_bool(crate::plugins::ENABLED_KEY));
}

/// Fill the Plugins tab and wire its callbacks.
///
/// Like the rest of this dialog, the on/off toggles are not written as they
/// are clicked - `save_plugins` writes them on Ok. Approve is the exception:
/// consent is a decision in its own right, not a preference, so it is stored
/// immediately and Cancel does not take it back.
fn wire_plugins(d: &PreferencesDialog, ui: &Rc<Ui>) {
    refresh_plugins(d, ui);
    let dir = crate::plugins::plugin_dir(&ui.env);

    {
        let weak = d.as_weak();
        d.on_toggle_plugin(move |index, on| {
            let Some(dd) = weak.upgrade() else { return };
            let m = dd.get_plugins();
            let Some(mut row) = m.row_data(index as usize) else { return };
            row.enabled = on;
            m.set_row_data(index as usize, row);
            // Ticking search beside the old Torznab plugin warns at once, not
            // after Ok.
            let search_on = m.iter().any(|r| r.name == "search" && r.enabled);
            for i in 0..m.row_count() {
                let Some(mut r) = m.row_data(i) else { continue };
                let replaced = crate::plugins::replaced_by_search(&r.name, r.enabled, search_on);
                if r.replaced != replaced {
                    r.replaced = replaced;
                    m.set_row_data(i, r);
                }
            }
        });
    }

    {
        let (weak, u, dir2) = (d.as_weak(), ui.clone(), dir.clone());
        d.on_approve_plugin(move |index| {
            let Some(dd) = weak.upgrade() else { return };
            let Some(row) = dd.get_plugins().row_data(index as usize) else { return };
            // Approve what the person was shown, and only if that is still
            // what the script asks for. Re-read from disk, because the file
            // may have changed since the row was drawn - an edit, or an
            // update fetched from the web interface - and granting the new
            // set would approve permissions nobody saw. Changed: show the new
            // set instead, for a second look.
            let name = row.name.to_string();
            let Some(now) = crate::plugins::scan(&dir2, &u.cfg).into_iter().find(|p| p.name == name) else {
                return refresh_plugins(&dd, &u);
            };
            if permissions_text(&u.tr.borrow(), &now) != row.permissions.as_str() {
                return refresh_plugins(&dd, &u);
            }
            crate::plugins::grant(&u.cfg, &name, &now.requested);
            // Approval is stored immediately rather than on Ok, so the host is
            // told immediately too - otherwise approving a plugin would look
            // like nothing had happened until the next start.
            crate::plugins::reload(u.session.clone(), u.cfg.clone(), u.env.clone());
            // Model only - re-wiring here would re-register this very callback.
            refresh_plugins(&dd, &u);
        });
    }

    {
        // Like Approve, done at once rather than on Ok: it is a thing done to
        // the folder, not a setting.
        let (weak, u, dir2) = (d.as_weak(), ui.clone(), dir.clone());
        d.on_install_shipped_plugin(move |index| {
            let Some(dd) = weak.upgrade() else { return };
            let Some(row) = dd.get_plugins().row_data(index as usize) else { return };
            if let Err(err) = crate::plugins::install_shipped(&dir2, &row.name) {
                tracing::error!("plugin {}: could not install the shipped copy: {err}", row.name);
            }
            crate::plugins::reload(u.session.clone(), u.cfg.clone(), u.env.clone());
            refresh_plugins(&dd, &u);
        });
    }

    {
        let weak = d.as_weak();
        d.on_configure_plugin(move |index| {
            let Some(dd) = weak.upgrade() else { return };
            let Some(row) = dd.get_plugins().row_data(index as usize) else {
                return;
            };
            // Asks the plugin rather than opening its window: what
            // "configure" means is the plugin's decision, and one without a
            // window might do something else entirely.
            crate::plugins::ui::post(crate::plugins::ui::UiEvent::Configure {
                plugin: row.name.to_string(),
            });
        });
    }

    {
        let weak = d.as_weak();
        d.on_open_plugin(move |index| {
            let Some(dd) = weak.upgrade() else { return };
            let Some(row) = dd.get_plugins().row_data(index as usize) else {
                return;
            };
            pluginwindow::open(row.name.as_ref());
        });
    }

    // Installing and updating. The file is read and checked here; anything
    // fetched is fetched on a thread of its own, and the list and the
    // sentence under it are put back on the UI thread when it is done.
    {
        let (weak, u, dir) = (d.as_weak(), ui.clone(), dir.clone());
        d.on_install_plugin_file(move || {
            let Some(dd) = weak.upgrade() else { return };
            let picker = rfd::FileDialog::new()
                .set_title(u.tr.borrow().i18n("plugins_install_file"))
                .add_filter("Rhai, Lua", &["rhai", "lua"]);
            let picked = ask(picker, |p| p.pick_file());
            let Some(file) = picked else { return };
            let result = crate::plugins::install::install_file(&u.cfg, &dir, &file);
            installed(&dd, &u, result);
        });
    }
    {
        let (weak, u, dir) = (d.as_weak(), ui.clone(), dir.clone());
        d.on_install_plugin_url(move |url| {
            let Some(dd) = weak.upgrade() else { return };
            let url = url.trim().to_owned();
            if url.is_empty() {
                return;
            }
            let fetch = match crate::plugins::install::fetcher(u.session.handle(), &u.cfg) {
                Ok(fetch) => fetch,
                Err(err) => return installed(&dd, &u, Err(err)),
            };
            dd.set_plugin_install_busy(true);
            let (weak, u, dir, cfg) = (dd.as_weak(), u.clone(), dir.clone(), u.cfg.clone());
            off_thread(
                move || crate::plugins::install::install_url(&cfg, &fetch, &dir, &url, false),
                move |result| {
                    if let Some(dd) = weak.upgrade() {
                        installed(&dd, &u, result);
                    }
                },
            );
        });
    }
    {
        let (weak, u, dir) = (d.as_weak(), ui.clone(), dir.clone());
        d.on_update_plugins(move || {
            let Some(dd) = weak.upgrade() else { return };
            let fetch = match crate::plugins::install::fetcher(u.session.handle(), &u.cfg) {
                Ok(fetch) => fetch,
                Err(err) => return installed(&dd, &u, Err(err)),
            };
            dd.set_plugin_install_busy(true);
            dd.set_plugin_install_status(u.tr.borrow().i18n("plugins_checking").into());
            let (weak, u, dir) = (dd.as_weak(), u.clone(), dir.clone());
            off_thread(
                move || crate::plugins::install::update_all(&fetch, &dir),
                move |done| {
                    if let Some(dd) = weak.upgrade() {
                        updated(&dd, &u, done);
                    }
                },
            );
        });
    }

    {
        let dir = dir.clone();
        d.on_open_plugin_folder(move || {
            // Created on demand: the folder does not exist until someone wants
            // it, and "open" on a missing path just fails silently.
            if let Err(err) = std::fs::create_dir_all(&dir) {
                tracing::error!("cannot create {}: {err}", dir.display());
                return;
            }
            utils::open_target(&dir.to_string_lossy());
        });
    }
}

/// Run `work` on a thread of its own, then `done` with its result back on
/// the UI thread - where `done` may hold what is not `Send`, such as the `Ui`.
fn off_thread<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static, done: impl FnOnce(T) + 'static) {
    let (tx, rx) = futures::channel::oneshot::channel();
    std::thread::spawn(move || drop(tx.send(work())));
    let spawned = slint::spawn_local(async move {
        if let Ok(value) = rx.await {
            done(value);
        }
    });
    if let Err(err) = spawned {
        tracing::error!("could not wait for background work: {err}");
    }
}

/// Show how an install went, and the folder as it now is. A new plugin is
/// picked up at once if plugins are on - it still waits for approval if it
/// asks for anything.
fn installed(d: &PreferencesDialog, ui: &Rc<Ui>, result: Result<String, String>) {
    let tr = ui.tr.borrow();
    let text = match result {
        Ok(name) => tr.i18n_args("plugins_installed", &[&name]),
        Err(err) => tr.i18n_args("plugins_install_failed", &[&err]),
    };
    drop(tr);
    d.set_plugin_install_busy(false);
    d.set_plugin_install_status(text.into());
    crate::plugins::reload(ui.session.clone(), ui.cfg.clone(), ui.env.clone());
    refresh_plugins(d, ui);
}

fn updated(d: &PreferencesDialog, ui: &Rc<Ui>, done: Vec<crate::plugins::install::Update>) {
    let tr = ui.tr.borrow();
    let text = if done.is_empty() {
        tr.i18n("plugins_up_to_date")
    } else {
        done.iter()
            .map(|u| match &u.error {
                None => tr.i18n_args("plugins_updated", &[&u.name, &u.from, &u.to]),
                Some(err) => tr.i18n_args("plugins_update_failed", &[&u.name, err]),
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    drop(tr);
    d.set_plugin_install_busy(false);
    d.set_plugin_install_status(text.into());
    if done.iter().any(|u| u.error.is_none()) {
        crate::plugins::reload(ui.session.clone(), ui.cfg.clone(), ui.env.clone());
    }
    refresh_plugins(d, ui);
}

/// Write the Plugins tab back. Called from `save_preferences`.
fn save_plugins(d: &PreferencesDialog, ui: &Rc<Ui>) {
    ui.cfg
        .set(crate::plugins::ENABLED_KEY, &d.get_plugins_enabled());
    for row in d.get_plugins().iter() {
        crate::plugins::set_enabled(&ui.cfg, row.name.as_str(), row.enabled);
    }
    // Applied now, not at the next start: the host stops what is running,
    // drops what it drew and loads whatever these settings now say. Everything
    // else in this dialog takes effect on Ok, and plugins should not be the
    // one tab where a toggle appears to do nothing.
    crate::plugins::reload(ui.session.clone(), ui.cfg.clone(), ui.env.clone());
}

/// Open the Preferences dialog, built fresh each time.
///
/// There is no kept window to re-show: a dialog is dropped when it closes, so
/// every open starts from the stored settings rather than from whatever the
/// last one was left holding.
fn open_preferences(ui: &Rc<Ui>) {
    if let Some(existing) = ui.prefs_dialog.borrow().as_ref() {
        // Reload rather than just re-showing: the dialog is kept alive between
        // opens, so without this it comes back holding whatever was last typed
        // - including a password still sitting in the field, and settings that
        // may have changed underneath it since. Not while it is still on
        // screen, though: a quick second click on the toolbar button lands
        // here before the main window is blocked, and reloading then threw
        // away whatever was being edited.
        if !existing.window().is_visible() {
            fill_preferences(existing, ui);
        }
        let _ = existing.show();
        // Re-clamped on every open, not just the first: the dialog is kept
        // alive between opens, so if it was last used on another monitor it
        // would otherwise keep that screen's limit on this one.
        clamp_to_screen(existing);
        return;
    }

    let Ok(dialog) = PreferencesDialog::new()
        .inspect_err(|err| tracing::error!("cannot create the preferences dialog: {err}"))
    else {
        return;
    };

    fill_preferences(&dialog, ui);
    {
        let colors = dialog.global::<ColorText>();
        colors.on_hex(|c| format!("#{:02x}{:02x}{:02x}", c.red(), c.green(), c.blue()).into());
        colors.on_after_edit(|old, new| crate::cli::color_after_edit(&old, &new).into());
        colors.set_palette(ModelRc::new(VecModel::from(color_palette())));
        colors.on_parse(|t| {
            crate::cli::parse_color(&t)
                .map(|(r, g, b)| slint::Color::from_rgb_u8(r, g, b))
                .unwrap_or_default()
        });
    }

    {
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_accepted(move || {
            let Some(d) = weak.upgrade() else { return };
            let renderer_before = u.cfg.get_string("ui.renderer").unwrap_or_default();
            save_preferences(&d, &u);
            let renderer_now = u.cfg.get_string("ui.renderer").unwrap_or_default();
            // After the settings are written, not before: restart reads them
            // back from the database.
            let web_ok = apply_web(&d, &u);
            // Theme and language both have to be pushed into the main
            // window; everything else it re-reads on the next tick.
            if let Some(window) = u.main.borrow().as_ref().and_then(|w| w.upgrade()) {
                apply_language(&window, &u);
                let theme = theme_id(&u.cfg);
                modal::theme_title_bar(&window, &theme);
                // Preferences stays open after Ok, so it switches too.
                modal::theme_title_bar(&d, &theme);
                window.set_theme_id(theme.into());
            }
            // Rebuild the librqbit session with the new settings, exactly as
            // mainwindow.rs does after its dialog closes.
            u.session.apply_settings(&u.env, &u.cfg);
            // Everything else has been saved and applied by now, so staying
            // open costs nothing and pressing Ok again is a legitimate retry.
            // Only the web interface holds the dialog back, because it is the
            // only setting here that can be refused outright.
            if web_ok {
                dismiss(&u, &d);
            }
            // Last, so the question comes up over the main window rather than
            // under a Preferences about to close.
            if renderer_now != renderer_before
                && RUNNING_RENDERER.get().is_none_or(|running| *running != renderer_now)
            {
                ask_restart(&u, &renderer_before);
            }
        });
    }
    dialog.on_cancelled(closer(&dialog, ui));
    dialog.on_browse_save_path(browse(&dialog, ui, "save_path", PreferencesDialog::set_save_path));
    dialog.on_browse_incomplete(browse(
        &dialog,
        ui,
        "incomplete_path",
        PreferencesDialog::set_incomplete_path,
    ));
    dialog.on_browse_move_completed(browse(
        &dialog,
        ui,
        "move_completed_path",
        PreferencesDialog::set_move_completed_path,
    ));
    dialog.on_browse_watch(browse(&dialog, ui, "watch_path", PreferencesDialog::set_watch_path));
    {
        // A `for` over a model cannot write back through the loop variable, so
        // the checkbox reports and this puts the answer in the model.
        let weak = dialog.as_weak();
        dialog.on_schedule_day_toggled(move |day, on| {
            if let Some(d) = weak.upgrade() {
                d.get_schedule_days().set_row_data(day as usize, on);
            }
        });
    }
    dialog.on_browse_ipfilter(browse_file(&dialog, ui, "ip_filter", &[], PreferencesDialog::set_ipfilter_path));
    {
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_set_db_encryption(move |on| {
            let Some(d) = weak.upgrade() else { return };
            d.set_db_error(set_db_encryption(&u, on).unwrap_or_default().into());
            show_db_state(&d, &u);
        });
    }
    {
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_export_settings(move || {
            let Some(d) = weak.upgrade() else { return };
            let picker = rfd::FileDialog::new()
                .set_title(u.tr.borrow().i18n("export_settings"))
                .set_file_name("nanotorrent-settings.json")
                .add_filter("JSON", &["json"]);
            let Some(target) = ask(picker, |p| p.save_file()) else {
                return;
            };
            let done = crate::core::dbexport::export(&u.db)
                .and_then(|json| Ok(std::fs::write(&target, json)?));
            show_db_note(&d, &u, done.map(|()| u.tr.borrow().i18n("settings_exported")));
        });
    }
    {
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_import_settings(move || {
            let Some(d) = weak.upgrade() else { return };
            let picker = rfd::FileDialog::new()
                .set_title(u.tr.borrow().i18n("import_settings"))
                .add_filter("JSON", &["json"]);
            let Some(source) = ask(picker, |p| p.pick_file()) else {
                return;
            };
            let done = std::fs::read_to_string(&source)
                .map_err(anyhow::Error::from)
                .and_then(|json| crate::core::dbexport::import(&u.db, &json))
                .map(|report| report.summary(&u.tr.borrow()));
            // Re-read BEFORE reporting: the dialog is showing what was just
            // overwritten, and Ok would write those stale values straight back
            // over the import. `load_preferences` also clears the note, which
            // is why the report goes in afterwards.
            if done.is_ok() {
                fill_preferences(&d, &u);
            }
            show_db_note(&d, &u, done);
        });
    }
    {
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_add_tag(move || {
            let Some(d) = weak.upgrade() else { return };
            // `ensure_tag` trims and refuses a blank, and gives back the
            // existing tag when the name is already taken - so typing one twice
            // is not an error and does not make a second.
            if u.cfg.ensure_tag(&d.get_new_tag()).is_some() {
                d.set_new_tag(SharedString::new());
                show_tags(&d, &u);
            }
        });
    }
    {
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_delete_tag(move || {
            let Some(d) = weak.upgrade() else { return };
            let index = d.get_tag_index();
            if let Some(tag) = u.cfg.get_tags().get(index.max(0) as usize) {
                // Takes it off every torrent too - see `delete_tag`.
                u.cfg.delete_tag(tag.id);
                show_tags(&d, &u);
            }
        });
    }
    dialog.on_set_associations(|| match crate::core::file_assoc::register_torrent() {
        Ok(()) => tracing::info!("registered .torrent and magnet associations"),
        Err(err) => tracing::error!("could not register associations: {err:#}"),
    });

    present(ui, &ui.prefs_dialog, dialog);
}

/// Fill every Preferences tab, the rule, web and plugin ones included, from
/// the settings database.
fn fill_preferences(d: &PreferencesDialog, ui: &Rc<Ui>) {
    load_preferences(d, ui);
    wire_rules(d, ui);
    wire_web(d, ui);
    wire_plugins(d, ui);
}

/// Translated strings for a combo box, in the order of `keys`.
fn strings(ui: &Ui, keys: &[&str]) -> ModelRc<SharedString> {
    let tr = ui.tr.borrow();
    ModelRc::new(VecModel::from(
        keys.iter().map(|key| ui_string(&tr, key)).collect::<Vec<_>>(),
    ))
}

/// The Preferences checkboxes that are one stored setting each: the dialog's
/// setter and getter, and the key. Written once, so a checkbox cannot be loaded
/// from one key and saved to another. `$each` gets the rows.
macro_rules! checkbox_settings {
    ($each:ident) => {
        $each! {
        set_skip_add_dialog get_skip_add_dialog "skip_add_torrent_dialog";
        set_show_in_tray get_show_in_tray "show_in_notification_area";
        set_minimize_to_tray get_minimize_to_tray "minimize_to_notification_area";
        set_check_updates get_check_updates "update_checks.enabled";
        set_show_padding_files get_show_padding_files "ui.show_padding_files";
        set_speed_in_title get_speed_in_title "ui.speed_in_title";
        set_state_colors get_state_colors "ui.state_colors";
        set_selected_outline get_selected_outline "ui.selected_text_outline";
        set_selected_shadow get_selected_shadow "ui.selected_text_shadow";
        set_start_with_system get_start_with_system "ui.autostart";
        set_pause_on_low_disk get_pause_on_low_disk "pause_on_low_disk_space";
        set_limit_download get_limit_download "libtorrent.enable_download_rate_limit";
        set_limit_upload get_limit_upload "libtorrent.enable_upload_rate_limit";
        set_enable_dht get_enable_dht "libtorrent.enable_dht";
        set_enable_lsd get_enable_lsd "libtorrent.enable_lsd";
        set_enable_upnp get_enable_upnp "libtorrent.enable_upnp";
        set_enable_utp get_enable_utp "libtorrent.enable_utp";
        set_enable_pex get_enable_pex "libtorrent.enable_pex";
        set_enable_geoip get_enable_geoip "geoip.enabled";
        set_enable_ipfilter get_enable_ipfilter "ipfilter.enabled";
        set_require_outgoing_encryption get_require_outgoing_encryption "libtorrent.require_outgoing_encryption";
        set_require_incoming_encryption get_require_incoming_encryption "libtorrent.require_incoming_encryption";
        set_anonymous_mode get_anonymous_mode "libtorrent.anonymous_mode";
        set_strict_network get_strict_network "network.strict";
        set_proxy_hostnames get_proxy_hostnames "libtorrent.proxy_hostnames";
        set_proxy_peers get_proxy_peers "libtorrent.proxy_peers";
        set_proxy_trackers get_proxy_trackers "libtorrent.proxy_trackers";
        set_incomplete_enabled get_incomplete_enabled "downloads.incomplete_enabled";
        set_incomplete_extension get_incomplete_extension "downloads.incomplete_extension";
        set_move_completed get_move_completed "move_completed_downloads";
        set_watch_enabled get_watch_enabled "watch.enabled";
        set_watch_start get_watch_start "watch.start";
        set_alt_enabled get_alt_enabled "speed.alt_enabled";
        set_schedule_enabled get_schedule_enabled "speed.schedule_enabled";
        set_share_limits_enabled get_share_limits_enabled "queue.share_limit_enabled";
        set_confirm_remove get_confirm_remove CONFIRM_REMOVE_KEY;
        set_confirm_tracker get_confirm_tracker CONFIRM_TRACKER_KEY;
        set_notify_complete get_notify_complete crate::core::toast::ENABLED_KEY;
        }
    };
}

/// Preferences' text fields that are a setting as typed. The network bind
/// interface is not one: it is trimmed on the way in.
macro_rules! text_settings {
    ($each:ident) => {
        $each! {
        set_save_path get_save_path "default_save_path";
        set_ipfilter_path get_ipfilter_path "ipfilter.file_path";
        set_proxy_host get_proxy_host "libtorrent.proxy_host";
        set_proxy_username get_proxy_username "libtorrent.proxy_username";
        set_proxy_password get_proxy_password "libtorrent.proxy_password";
        set_incomplete_path get_incomplete_path "downloads.incomplete_path";
        set_move_completed_path get_move_completed_path "move_completed_downloads_path";
        set_watch_path get_watch_path "watch.path";
        }
    };
}

/// Preferences' number fields: shown empty when unset, and stored only when
/// what was typed is a number (`set_num`).
macro_rules! number_settings {
    ($each:ident) => {
        $each! {
        set_low_disk_limit get_low_disk_limit "pause_on_low_disk_space_limit";
        set_active_limit get_active_limit "libtorrent.active_limit";
        set_active_downloads get_active_downloads "libtorrent.active_downloads";
        set_active_seeds get_active_seeds "libtorrent.active_seeds";
        set_download_limit get_download_limit "libtorrent.download_rate_limit";
        set_upload_limit get_upload_limit "libtorrent.upload_rate_limit";
        set_proxy_port get_proxy_port "libtorrent.proxy_port";
        }
    };
}

/// Fill the plain settings from the database.
///
/// Called on open and again on re-open: the dialog is kept alive between
/// showings, so without this it would still hold whatever was typed last time.
fn load_preferences(d: &PreferencesDialog, ui: &Rc<Ui>) {
    let cfg = &ui.cfg;
    macro_rules! load {
        ($($set:ident $get:ident $key:expr;)*) => { $( d.$set(cfg.get_bool($key)); )* };
    }
    checkbox_settings!(load);
    // A stored string, or "" when there is none.
    let text = |key: &str| -> SharedString { cfg.get_string(key).unwrap_or_default().into() };
    macro_rules! load_text {
        ($($set:ident $get:ident $key:expr;)*) => { $( d.$set(text($key)); )* };
    }
    text_settings!(load_text);
    macro_rules! load_number {
        ($($set:ident $get:ident $key:expr;)*) => { $( d.$set(num(cfg.get_int($key))); )* };
    }
    number_settings!(load_number);

    // Translator::languages(), not EMBEDDED_LANGS: that is raw alphabetical
    // (build.rs sorts the filenames), whereas this puts English first and
    // sorts the rest - the order the list is meant to read in.
    //
    // Names, not locale tags: Translator carries the endonym for each one.
    let langs: Vec<SharedString> = ui.tr.borrow()
        .languages()
        .iter()
        .map(|l| SharedString::from(l.name.as_str()))
        .collect();
    let current = cfg
        .get_string("locale_name")
        .unwrap_or_else(|| String::from(crate::DEFAULT_LOCALE));
    // Matched on the locale, not the label: `langs` holds display names now,
    // so comparing the saved "nl-NL" against them never hit and the picker
    // always came up on English.
    let index = ui.tr.borrow()
        .languages()
        .iter()
        .position(|l| l.locale.eq_ignore_ascii_case(&current))
        .unwrap_or(0);
    // Model FIRST, then the index. Assigning a ComboBox's model resets its
    // current-index, so setting the index first left every language showing
    // English - entry 0 - however well the locale had been matched above.
    d.set_languages(ModelRc::new(VecModel::from(langs)));
    d.set_language_index(index as i32);

    d.set_themes(strings(ui, &["theme_system", "theme_light", "theme_dark"]));
    d.set_theme_index(position(THEMES, cfg.get_string("theme_id").as_deref()));

    d.set_close_actions(strings(
        ui,
        &["close_ask_every_time", "close_minimize_short", "close_exit"],
    ));
    // close_action is persistent - it survives restore-defaults, unlike the rest.
    d.set_close_action_index(position(CLOSE_ACTIONS, cfg.get_persistent("ui.close_action").as_deref()));

    let texts: Vec<SharedString> = STATE_COLOR_SETTINGS
        .iter()
        .map(|(name, _)| {
            crate::cli::find(name)
                .and_then(|s| cfg.get_string(s.key))
                .unwrap_or_default()
                .into()
        })
        .collect();
    d.set_state_color_texts(ModelRc::new(VecModel::from(texts)));
    d.set_autostart_available(crate::core::autostart::available());
    d.set_startup_window_index(position(crate::cli::STARTUP_WINDOWS, cfg.get_string("ui.startup_window").as_deref()));
    d.set_renderer_index(position(crate::cli::RENDERERS, cfg.get_string("ui.renderer").as_deref()));
    // Windows only, and not inside the MSIX container: there the writes are
    // virtualised where the shell cannot see them, so the button would claim to
    // do something and do nothing. The manifest declares the associations for a
    // packaged install anyway.
    d.set_can_associate(cfg!(windows) && crate::core::environment::needs_own_windows_identity());

    // Listen interfaces are rows in their own table; the dialog edits the
    // first, which is what the Win32 one does too.
    let iface = cfg.get_listen_interfaces().into_iter().next();
    d.set_listen_address(
        iface
            .as_ref()
            .map(|i| i.address.clone())
            .unwrap_or_else(|| String::from("0.0.0.0"))
            .into(),
    );
    d.set_listen_port(num(iface.as_ref().map(|i| i.port as i64)));

    d.set_proxy_types(strings(
        ui,
        &[
            "proxy_type_none",
            "socks4",
            "socks5",
            "socks5_with_credentials",
            "http",
            "http_with_credentials",
        ],
    ));
    d.set_proxy_type_index(cfg.get_int("libtorrent.proxy_type").unwrap_or(0) as i32);
    d.set_bind_interface(text("network.bind_interface"));

    // "None" first, so index 0 is always the no-label choice and the rest line
    // up with `get_labels()`.
    let labels = cfg.get_labels();
    d.set_watch_label_names(menu_model(
        labels.iter().map(|l| l.name.clone()),
        &ui_string(&ui.tr.borrow(), "none"),
    ));
    let want = cfg.get_int("watch.label_id").unwrap_or(-1);
    d.set_watch_label_index(
        labels
            .iter()
            .position(|l| i64::from(l.id) == want)
            .map_or(0, |at| at as i32 + 1),
    );

    // Speed.
    d.set_alt_download_limit(cfg.get_int("speed.alt_download_rate").unwrap_or(0).to_string().into());
    d.set_alt_upload_limit(cfg.get_int("speed.alt_upload_rate").unwrap_or(0).to_string().into());
    d.set_schedule_from(clock(cfg.get_int("speed.schedule_from").unwrap_or(480)).into());
    d.set_schedule_to(clock(cfg.get_int("speed.schedule_to").unwrap_or(1320)).into());
    d.set_weekday_names(ModelRc::new(VecModel::from(
        (0..7)
            .map(|day| ui_string(&ui.tr.borrow(), &format!("weekday_{day}")))
            .collect::<Vec<_>>(),
    )));
    let mask = cfg.get_int("speed.schedule_days").unwrap_or(127);
    d.set_schedule_days(ModelRc::new(VecModel::from(
        (0..7).map(|day| mask & (1 << day) != 0).collect::<Vec<bool>>(),
    )));

    // Queue and seeding. The ratio is stored in hundredths and shown as a
    // ratio, which is the whole reason it goes through a string here.
    d.set_share_ratio_limit(
        format!("{:.2}", cfg.get_int("libtorrent.share_ratio_limit").unwrap_or(0) as f64 / 100.0)
            .into(),
    );
    d.set_seed_time_limit(cfg.get_int("queue.seed_time_limit").unwrap_or(-1).to_string().into());
    d.set_share_actions(strings(
        ui,
        &["share_action_pause", "share_action_remove", "share_action_remove_data"],
    ));
    d.set_share_action_index(position(SHARE_ACTIONS, cfg.get_string("queue.share_limit_action").as_deref()));

    show_tags(d, ui);

    d.set_db_error(SharedString::new());
    d.set_db_note(SharedString::new());
    show_db_state(d, ui);
}

/// Refill the tag picker, keeping the selection in range.
fn show_tags(d: &PreferencesDialog, ui: &Rc<Ui>) {
    let names: Vec<SharedString> = ui
        .cfg
        .get_tags()
        .into_iter()
        .map(|t| t.name.into())
        .collect();
    // Clamped rather than reset: deleting the last tag would otherwise leave
    // the box pointing past the end of the list.
    let index = d.get_tag_index().min(names.len() as i32 - 1);
    d.set_tag_names(ModelRc::new(VecModel::from(names)));
    d.set_tag_index(index);
}

/// Turn database encryption on or off. Returns why it failed, or `None`.
///
/// Shared by the Database tab and the one-time prompt, so both leave the key
/// file and the database in the same agreed state - the ordering that matters
/// lives in [`crate::core::database::Database::set_encryption`].
///
/// This blocks the UI thread while the file is rewritten. It is a settings
/// database - kilobytes - and doing it on a worker would mean every other
/// reader waiting on the same mutex anyway, just without a frozen frame to
/// show for it.
fn set_db_encryption(ui: &Rc<Ui>, on: bool) -> Option<String> {
    match ui.db.set_encryption(&ui.env, on) {
        Ok(_) => None,
        Err(err) => {
            tracing::error!("the database conversion failed: {err:#}");
            Some(format!(
                "{}: {err:#}",
                ui.tr.borrow().i18n("database_failed")
            ))
        }
    }
}

/// The ratios the context menu offers. Not settings: they are the values
/// people pick, and a menu with nowhere to type has to choose some.
const RATIO_PRESETS: [f64; 4] = [1.0, 2.0, 3.0, 5.0];

/// The seeding times the context menu offers, in minutes. Formatted with the
/// same bare h/m suffixes the ETA column uses, so nothing new needs
/// translating.
const SEED_TIME_PRESETS: [i64; 4] = [30, 60, 360, 1440];

/// The context menu's ratio and seed-time choices: "follow the global
/// setting", "none", then `presets` as they read.
fn limit_choices(ui: &Ui, presets: impl Iterator<Item = String>) -> ModelRc<SharedString> {
    let tr = ui.tr.borrow();
    let leading = [ui_string(&tr, "share_ratio_global"), ui_string(&tr, "share_ratio_none")];
    ModelRc::new(VecModel::from(
        leading.into_iter().chain(presets.map(SharedString::from)).collect::<Vec<_>>(),
    ))
}

/// The limit a `limit_choices` index stands for.
///
/// 0 is "follow the global setting", which is NULL in the column - not
/// `zero`, which would mean "stop immediately" and is what 1 picks.
fn preset<T: Copy>(index: i32, presets: &[T], zero: T) -> Option<T> {
    match index {
        0 => None,
        1 => Some(zero),
        other => presets.get(other as usize - 2).copied(),
    }
}

/// Apply a context-menu choice to every selected torrent, then show it
/// straight away rather than on the next tick.
fn for_targets(
    window: &slint::Weak<MainWindow>,
    ui: &Rc<Ui>,
    model: &Rc<VecModel<Row>>,
    act: impl Fn(&str),
) {
    for hash in ui.targets() {
        act(&hash);
    }
    if let Some(window) = window.upgrade() {
        refresh(&window, ui, model);
    }
}

/// The locale key for a priority level.
fn priority_key(level: i64) -> &'static str {
    match level {
        session::PRIORITY_SKIP => "priority_skip",
        session::PRIORITY_HIGH => "priority_high",
        session::PRIORITY_MAX => "priority_max",
        _ => "priority_normal",
    }
}

/// Move every selected torrent in the queue.
///
/// Top and Bottom are applied in the order that keeps a multiple selection
/// together: moving each in turn to the top would reverse them, so the list is
/// walked backwards for Top and forwards for Bottom.
fn move_in_queue(ui: &Rc<Ui>, targets: &[String], to: QueueMove) {
    let ordered: Vec<&String> = match to {
        QueueMove::Top => targets.iter().rev().collect(),
        _ => targets.iter().collect(),
    };
    for hash in ordered {
        ui.session.move_in_queue(hash, to);
    }
}

/// Ask for a folder, titled with a locale key.
fn pick_folder(ui: &Rc<Ui>, title_key: &str) -> Option<String> {
    let picker = rfd::FileDialog::new().set_title(ui.tr.borrow().i18n(title_key));
    ask(picker, |p| p.pick_folder()).map(|dir| dir.to_string_lossy().into_owned())
}

/// What a test has queued as the answers of the next native file dialogs,
/// in order. Nothing queued is a cancel.
#[cfg(test)]
pub(crate) static PICKS: std::sync::Mutex<Vec<std::path::PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Show a native file dialog: `show` is the picker's own call, `pick_file`
/// or the like.
///
/// Under test none is shown - a dialog would come up on the screen of whoever
/// runs `cargo test` - and the answer is taken from [`PICKS`] instead.
#[cfg(not(test))]
fn ask<T>(picker: rfd::FileDialog, show: impl FnOnce(rfd::FileDialog) -> Option<T>) -> Option<T> {
    show(picker)
}

#[cfg(test)]
fn ask<T: Picked>(_picker: rfd::FileDialog, _show: impl FnOnce(rfd::FileDialog) -> Option<T>) -> Option<T> {
    T::take(&mut PICKS.lock().unwrap())
}

/// How a dialog's answer is made from [`PICKS`]: one path, or all of them.
#[cfg(test)]
trait Picked: Sized {
    fn take(queued: &mut Vec<std::path::PathBuf>) -> Option<Self>;
}

#[cfg(test)]
impl Picked for std::path::PathBuf {
    fn take(queued: &mut Vec<std::path::PathBuf>) -> Option<Self> {
        (!queued.is_empty()).then(|| queued.remove(0))
    }
}

#[cfg(test)]
impl Picked for Vec<std::path::PathBuf> {
    fn take(queued: &mut Vec<std::path::PathBuf>) -> Option<Self> {
        (!queued.is_empty()).then(|| std::mem::take(queued))
    }
}

/// A Browse button's handler: ask for a folder with `pick_folder`, and put the
/// answer in the field `set` fills.
fn browse<T: slint::ComponentHandle + 'static>(
    dialog: &T,
    ui: &Rc<Ui>,
    title_key: &'static str,
    set: fn(&T, SharedString),
) -> impl Fn() + 'static {
    let (weak, u) = (dialog.as_weak(), ui.clone());
    move || {
        if let Some(dir) = pick_folder(&u, title_key)
            && let Some(d) = weak.upgrade()
        {
            set(&d, dir.into());
        }
    }
}

/// `browse` for a file. With `extensions`, `key` names the filter they make
/// up; without, it is the picker's title.
fn browse_file<T: slint::ComponentHandle + 'static>(
    dialog: &T,
    ui: &Rc<Ui>,
    key: &'static str,
    extensions: &'static [&'static str],
    set: fn(&T, SharedString),
) -> impl Fn() + 'static {
    let (weak, u) = (dialog.as_weak(), ui.clone());
    move || {
        let name = u.tr.borrow().i18n(key);
        let picker = rfd::FileDialog::new();
        let picker = if extensions.is_empty() {
            picker.set_title(name)
        } else {
            picker.add_filter(name, extensions)
        };
        if let Some(path) = ask(picker, |p| p.pick_file())
            && let Some(d) = weak.upgrade()
        {
            set(&d, path.to_string_lossy().as_ref().into());
        }
    }
}

/// Minutes past midnight as "HH:MM", for the schedule fields.
fn clock(minutes: i64) -> String {
    let minutes = minutes.clamp(0, 24 * 60 - 1);
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

/// The reverse. Anything that is not a time leaves the setting alone, which is
/// what `None` means to the caller - a half-typed "1" must not be read as
/// one minute past midnight and saved.
fn minutes_past_midnight(text: &str) -> Option<i64> {
    use chrono::Timelike;
    let t = chrono::NaiveTime::parse_from_str(text.trim(), "%H:%M").ok()?;
    Some(i64::from(t.hour() * 60 + t.minute()))
}

/// Write back the Downloads, Speed and Queue tabs.
///
/// Split out of `save_preferences` because it is a page of its own and that
/// function was already long. Every value here goes through the same rule as
/// the rest of the dialog: unparseable input leaves the stored setting alone
/// rather than writing a zero over it.
fn save_transfer(d: &PreferencesDialog, cfg: &crate::core::configuration::Configuration) {
    // Index 0 is "none"; everything after it indexes `get_labels()`.
    let labels = cfg.get_labels();
    let picked = menu_pick(d.get_watch_label_index(), &labels).map_or(-1, |l| i64::from(l.id));
    cfg.set("watch.label_id", &picked);

    if let Ok(kb) = d.get_alt_download_limit().trim().parse::<i64>() {
        cfg.set("speed.alt_download_rate", &kb.max(0));
    }
    if let Ok(kb) = d.get_alt_upload_limit().trim().parse::<i64>() {
        cfg.set("speed.alt_upload_rate", &kb.max(0));
    }
    if let Some(from) = minutes_past_midnight(&d.get_schedule_from()) {
        cfg.set("speed.schedule_from", &from);
    }
    if let Some(to) = minutes_past_midnight(&d.get_schedule_to()) {
        cfg.set("speed.schedule_to", &to);
    }
    // Seven checkboxes back into the bitmask the setting stores.
    let mask = d
        .get_schedule_days()
        .iter()
        .enumerate()
        .filter(|(_, on)| *on)
        .fold(0i64, |mask, (day, _)| mask | (1 << day));
    cfg.set("speed.schedule_days", &mask);

    // Shown as a ratio, stored in hundredths - see the migration.
    if let Ok(ratio) = d.get_share_ratio_limit().trim().parse::<f64>()
        && ratio.is_finite()
        && ratio >= 0.0
    {
        cfg.set("libtorrent.share_ratio_limit", &((ratio * 100.0).round() as i64));
    }
    if let Ok(minutes) = d.get_seed_time_limit().trim().parse::<i64>() {
        cfg.set("queue.seed_time_limit", &minutes);
    }
    cfg.set("queue.share_limit_action", &pick(SHARE_ACTIONS, d.get_share_action_index()));
}

/// Report what an export or import did, in the tab that asked for it.
fn show_db_note(d: &PreferencesDialog, ui: &Rc<Ui>, outcome: anyhow::Result<String>) {
    let (text, bad) = match outcome {
        Ok(text) => (text, false),
        Err(err) => {
            tracing::error!("settings transfer failed: {err:#}");
            (format!("{}: {err:#}", ui.tr.borrow().i18n("transfer_failed")), true)
        }
    };
    d.set_db_note(text.into());
    d.set_db_note_bad(bad);
}

/// The Database tab's read-only half: whether the file is encrypted, and where
/// its key lives.
///
/// Read from the file system rather than from a setting - see
/// [`crate::core::database::Database::open`] for why there could not be a
/// setting - so it is also what confirms a conversion actually happened.
fn show_db_state(d: &PreferencesDialog, ui: &Rc<Ui>) {
    d.set_db_encrypted(ui.db.is_encrypted());
    d.set_db_key_path(
        crate::core::dbkey::key_path(&ui.env)
            .to_string_lossy()
            .as_ref()
            .into(),
    );
}

/// Write every Preferences tab back.
///
/// Settings are applied live - the caller rebuilds the session and restarts
/// the web interface afterwards - so nothing here needs a restart to take
/// effect.
fn save_preferences(d: &PreferencesDialog, ui: &Rc<Ui>) {
    let cfg = &ui.cfg;
    // First, so everything below - autostart::sync, the session - reads the
    // new values.
    macro_rules! save {
        ($($set:ident $get:ident $key:expr;)*) => { $( cfg.set($key, &d.$get()); )* };
    }
    checkbox_settings!(save);
    macro_rules! save_text {
        ($($set:ident $get:ident $key:expr;)*) => { $( cfg.set($key, &d.$get().to_string()); )* };
    }
    text_settings!(save_text);
    macro_rules! save_number {
        ($($set:ident $get:ident $key:expr;)*) => { $( set_num(cfg, $key, &d.$get()); )* };
    }
    number_settings!(save_number);

    save_web(d, ui);
    save_plugins(d, ui);
    save_transfer(d, cfg);

    if let Some(lang) = ui.tr.borrow()
        .languages()
        .get(d.get_language_index().max(0) as usize)
    {
        cfg.set("locale_name", &lang.locale);
    }
    cfg.set(
        "theme_id",
        &pick(THEMES, d.get_theme_index()),
    );
    cfg.set_persistent(
        "ui.close_action",
        pick(CLOSE_ACTIONS, d.get_close_action_index()),
    );

    // Through the CLI's own setter, so a colour typed as "A371F7" is stored as
    // "#a371f7" and one that is not a colour is refused, keeping the old one.
    for ((name, _), text) in STATE_COLOR_SETTINGS.iter().zip(d.get_state_color_texts().iter()) {
        if let Some(s) = crate::cli::find(name)
            && let Err(err) = crate::cli::set(cfg, s, &text, &ui.tr.borrow())
        {
            tracing::warn!("{err:#}");
        }
    }
    cfg.set("ui.startup_window", &pick(crate::cli::STARTUP_WINDOWS, d.get_startup_window_index()).to_string());
    cfg.set("ui.renderer", &pick(crate::cli::RENDERERS, d.get_renderer_index()).to_string());
    crate::core::autostart::sync(cfg);

    if let Some(mut iface) = cfg.get_listen_interfaces().into_iter().next() {
        iface.address = d.get_listen_address().to_string();
        if let Ok(port) = d.get_listen_port().trim().parse::<i32>() {
            iface.port = port;
        }
        cfg.upsert_listen_interface(&iface);
    }

    cfg.set("libtorrent.proxy_type", &(d.get_proxy_type_index() as i64));
    cfg.set(
        "network.bind_interface",
        &d.get_bind_interface().trim().to_string(),
    );
}

/// A numeric setting as text for a LineEdit, empty when unset - so a field
/// with no value shows its placeholder rather than a misleading "0".
fn num(value: Option<i64>) -> SharedString {
    value.map(|v| v.to_string()).unwrap_or_default().into()
}

/// Write a numeric setting, ignoring input that is not a number.
///
/// Ignoring rather than zeroing: a field someone cleared or mistyped should
/// leave the stored value alone, not silently set a rate limit to 0.
fn set_num(cfg: &crate::core::configuration::Configuration, key: &str, text: &str) {
    if let Ok(value) = text.trim().parse::<i64>() {
        cfg.set(key, &value);
    }
}

/// Order the list by a column.
///
/// Compares the underlying `TorrentStatus` values, never the rendered cell
/// text. Sorting the strings is what the spike did and it is wrong the moment a
/// unit changes: "99.00 MB" sorts above "500.00 MB", and "9m" above "10m".
///
/// Column indices match `Cols.titles` in app.slint.
fn sort_rows(rows: &mut [TorrentStatus], column: usize, ascending: bool) {
    use std::cmp::Ordering;

    fn s(a: &str, b: &str) -> Ordering {
        a.to_lowercase().cmp(&b.to_lowercase())
    }

    rows.sort_by(|a, b| {
        let ord = match column {
            0 => s(&a.name, &b.name),
            1 => a.queue_position.cmp(&b.queue_position),
            2 => a.total_wanted.cmp(&b.total_wanted),
            3 => a.total_wanted_remaining.cmp(&b.total_wanted_remaining),
            4 => s(&format!("{:?}", a.state), &format!("{:?}", b.state)),
            // total_cmp, a total order over f32: availability and ratio are
            // computed, and a NaN must not panic the sort. It lands at one
            // end rather than anywhere.
            5 => a.progress.total_cmp(&b.progress),
            // No ETA sorts last ascending, which is where "unknown" belongs.
            6 => a.eta.is_none().cmp(&b.eta.is_none()).then(a.eta.cmp(&b.eta)),
            7 => a.download_payload_rate.cmp(&b.download_payload_rate),
            8 => a.upload_payload_rate.cmp(&b.upload_payload_rate),
            9 => a.availability.total_cmp(&b.availability),
            10 => a.ratio.total_cmp(&b.ratio),
            11 => a.seeds_current.cmp(&b.seeds_current),
            12 => a.peers_current.cmp(&b.peers_current),
            13 => a.added_on.cmp(&b.added_on),
            14 => a.completed_on.cmp(&b.completed_on),
            15 => s(&a.label_name, &b.label_name),
            16 => a.all_time_download.cmp(&b.all_time_download),
            17 => a.all_time_upload.cmp(&b.all_time_upload),
            _ => Ordering::Equal,
        };
        // Name breaks ties, so equal values do not shuffle between ticks -
        // the whole model is rebuilt every second and an unstable order would
        // make rows jump under the cursor.
        let ord = ord.then_with(|| s(&a.name, &b.name));
        if ascending { ord } else { ord.reverse() }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bittorrent::torrentstatus::State;

    /// A start on the GPU that left its trial file behind - it never drew a
    /// frame and never got to exit - sends the next start back to the CPU, and
    /// only a saved "gpu" is changed. No file, no change.
    #[test]
    fn a_gpu_start_that_died_falls_back_to_the_cpu() {
        let dir = crate::bittorrent::scratch_dir("gpu-trial");
        let db = std::sync::Arc::new(crate::core::database::Database::open_in_memory().unwrap());
        db.migrate().unwrap();
        let cfg = crate::core::configuration::Configuration::new(db);
        cfg.set("ui.renderer", &String::from("gpu"));

        gpu_fallback(&cfg, &dir);
        assert_eq!(cfg.get_string("ui.renderer").as_deref(), Some("gpu"), "changed with no trial file");

        drop(GpuTrial(dir.join(GPU_TRIAL)));
        std::fs::write(dir.join(GPU_TRIAL), "").unwrap();
        gpu_fallback(&cfg, &dir);
        assert_eq!(cfg.get_string("ui.renderer").as_deref(), Some("cpu"));
        assert!(!dir.join(GPU_TRIAL).exists(), "the trial file outlived its answer");

        // A trial ended normally takes its file with it.
        std::fs::write(dir.join(GPU_TRIAL), "").unwrap();
        drop(GpuTrial(dir.join(GPU_TRIAL)));
        assert!(!dir.join(GPU_TRIAL).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A dialog limit Slint sizes the same way whether the window shrinks to
    /// it or grows to it - see `whole_limit`.
    #[test]
    fn a_dialog_limit_is_a_whole_height_that_rounds_up() {
        // 1080px at 140% less the margins: 934.4px, which was a 935px window.
        assert_eq!(whole_limit(667.43, 1.4), 667.0); // 933.8 -> 934
        // 668 * 1.4 = 935.2 rounds DOWN, so it gives way to 667.
        assert_eq!(whole_limit(668.0, 1.4), 667.0);
        assert_eq!(whole_limit(700.5, 1.0), 700.0);
        assert_eq!(whole_limit(500.9, 2.0), 500.0);
        for scale in [1.0_f32, 1.25, 1.4, 1.5, 1.75, 2.0, 2.25] {
            for h in 300..1200 {
                let limit = whole_limit(h as f32 + 0.37, scale);
                let target = f64::from(limit) * f64::from(scale);
                assert_eq!(limit.fract(), 0.0);
                assert!(target.round() >= target, "{limit} at {scale}");
            }
        }
    }

    /// The swatches round to the codes people expect: the darkest red is
    /// #800000, not #7f0000 (the window_screenshots test clicks it).
    #[test]
    fn the_colour_swatches_round() {
        let p = color_palette();
        assert_eq!(p.len(), 84);
        let rgb = |c: slint::Color| (c.red(), c.green(), c.blue());
        assert_eq!(rgb(p[0]), (128, 0, 0));
        assert_eq!(rgb(p[4]), (0, 128, 0)); // 120°, l = 0.25
        assert_eq!(rgb(p[83]), (255, 255, 255));
    }

    /// A saved column order is made whole, and a move lands where asked.
    #[test]
    fn column_order_survives_bad_input_and_moves() {
        assert_eq!(column_order(None, &[0, 1, 2, 3]), vec![0, 1, 2, 3]);
        // Unknown, repeated and junk ids dropped; the missing one put back
        // after the column it follows by default.
        assert_eq!(column_order(Some("3, 1,1,9,x,-2,0"), &[0, 1, 2, 3]), vec![3, 1, 2, 0]);
        // A newer build's columns (4, 5 - shown after 1 by default) land after
        // 1 in an order saved before they existed, wherever 1 was moved to.
        assert_eq!(column_order(Some("2,1,0,3"), &[0, 1, 4, 5, 2, 3]), vec![2, 1, 4, 5, 0, 3]);
        assert_eq!(column_order(None, &DEFAULT_ORDER), DEFAULT_ORDER.to_vec());
        // Every column exactly once.
        let mut all = DEFAULT_ORDER.to_vec();
        all.sort_unstable();
        assert_eq!(all, (0..COLUMNS[0].len() as i32).collect::<Vec<_>>());
        assert_eq!(move_column(&[0, 1, 2, 3], 1, 3), vec![0, 2, 3, 1]);
        assert_eq!(move_column(&[0, 1, 2, 3], 3, 0), vec![3, 0, 1, 2]);
        assert_eq!(move_column(&[0, 1, 2, 3], 2, 99), vec![0, 1, 3, 2]);
        // Four 100px columns; 1 dragged. Over 0's left half: to the front, line
        // at 0. Over 3's right half: to the end, line at the right edge.
        let w = [100.0; 4];
        assert_eq!(drop_target(&w, &[0, 1, 2, 3], 1, 20.0), (0, 0.0));
        assert_eq!(drop_target(&w, &[0, 1, 2, 3], 1, 390.0), (3, 400.0));
        assert_eq!(drop_target(&w, &[0, 1, 2, 3], 1, 260.0), (2, 300.0));
    }

    /// The stored window geometry reads back as it was written, and a value
    /// no real window could have is refused rather than restored.
    #[test]
    fn window_geometry_round_trips_and_refuses_nonsense() {
        let g = Geometry { x: -1920, y: 40, w: 1280, h: 800, maximized: true };
        assert_eq!(g.to_string().parse::<Geometry>(), Ok(g));
        for bad in ["", "1,2,3", "0,0,0,0,false", "-32000,-32000,160,28,false", "a,b,c,d,e", "0,0,800,600,maybe"] {
            assert!(bad.parse::<Geometry>().is_err(), "{bad}");
        }
    }

    fn status(name: &str, size: i64, ratio: f32) -> TorrentStatus {
        TorrentStatus {
            added_on: chrono::Local::now(),
            info_hash: name.to_string(),
            name: name.to_string(),
            ratio,
            state: State::Downloading,
            total_wanted: size,
            ..Default::default()
        }
    }

    /// A folder's checkbox reaches every file below it, and only those: not a
    /// sibling whose name merely starts the same way.
    #[test]
    fn a_folder_holds_what_is_under_it_at_any_depth() {
        assert!(in_folder("Show/S01/e01.mkv", "Show"));
        assert!(in_folder("Show/S01/e01.mkv", "Show/S01"));
        assert!(in_folder("Show\\S01\\e01.mkv", "Show/S01"));
        assert!(in_folder("top.txt", ""));
        assert!(!in_folder("Show/S010/e01.mkv", "Show/S01"));
        assert!(!in_folder("Show/S01", "Show/S01"));
        assert!(!in_folder("Other/e01.mkv", "Show"));
    }

    /// The bug this exists to prevent: sorting the rendered text puts
    /// "99.00 MB" above "500.00 MB" because it compares "9" with "5".
    #[test]
    fn size_sorts_numerically_not_as_text() {
        let mut rows = vec![
            status("small", 99 * 1024 * 1024, 0.0),
            status("big", 500 * 1024 * 1024, 0.0),
        ];
        sort_rows(&mut rows, 2, true);
        assert_eq!(rows[0].name, "small");
        assert_eq!(rows[1].name, "big");
    }

    #[test]
    fn direction_reverses() {
        let mut rows = vec![status("b", 2, 0.0), status("a", 1, 0.0)];
        sort_rows(&mut rows, 0, true);
        assert_eq!(rows[0].name, "a");
        sort_rows(&mut rows, 0, false);
        assert_eq!(rows[0].name, "b");
    }

    #[test]
    fn equal_values_keep_a_stable_order() {
        // Every tick rebuilds the model; without a tiebreak, rows with equal
        // values could swap places under the pointer.
        let mut rows = vec![
            status("charlie", 10, 1.0),
            status("alpha", 10, 1.0),
            status("bravo", 10, 1.0),
        ];
        sort_rows(&mut rows, 2, true);
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "bravo", "charlie"]);
    }

    #[test]
    fn a_nan_does_not_panic() {
        // availability is computed and can be NaN; sort_by with a comparator
        // that unwrapped partial_cmp would abort here.
        let mut rows = vec![status("a", 1, f32::NAN), status("b", 1, 1.0)];
        sort_rows(&mut rows, 10, true);
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn missing_eta_sorts_last_when_ascending() {
        let mut with = status("has-eta", 1, 0.0);
        with.eta = Some(std::time::Duration::from_secs(60));
        let mut rows = vec![status("no-eta", 1, 0.0), with];
        sort_rows(&mut rows, 6, true);
        assert_eq!(rows[0].name, "has-eta");
    }
}

/// The project's own site, shown in About and opened when it is clicked.
const WEBSITE: &str = "https://www.nanotorrent.org";

/// What a plugin author needs: the plugin API the host exposes. Linked from Help
/// rather than only from the site, because the people who want it are the ones
/// already looking at the Plugins tab.
const PLUGIN_DOCS: &str = "https://www.nanotorrent.org/plugins.html";

/// Who wrote it, and where to find them - the second link in About.
const DEVELOPER: &str = "Power2All";
const DEVELOPER_URL: &str = "https://www.power2all.com";

/// Open the About box: version, build stamp and a link to the project site.
fn open_about(ui: &Rc<Ui>) {
    if let Some(existing) = ui.about_dialog.borrow().as_ref() {
        let _ = existing.show();
        return;
    }

    let Ok(dialog) = AboutDialog::new()
        .inspect_err(|err| tracing::error!("cannot create the about dialog: {err}"))
    else {
        return;
    };

    dialog.set_version(crate::buildinfo::version().into());
    dialog.set_build_stamp(crate::buildinfo::build_stamp().into());
    dialog.set_website(WEBSITE.into());
    dialog.set_developer(DEVELOPER.into());

    dialog.on_open_developer(|| {
        utils::open_target(DEVELOPER_URL);
    });

    dialog.on_open_website(|| {
        // `open` picks the platform's handler, so this is the one place the
        // three OSes need no branching.
        utils::open_target(WEBSITE);
    });
    dialog.on_closed(closer(&dialog, ui));

    present(ui, &ui.about_dialog, dialog);
}

/// Help > Command line: the same text `--help` prints.
///
/// It exists because the Windows release build is a GUI subsystem binary with
/// no console of its own, so that text is easy to never see.
fn open_cli_help(ui: &Rc<Ui>) {
    if let Some(existing) = ui.cli_help_dialog.borrow().as_ref() {
        let _ = existing.show();
        return;
    }

    let Ok(dialog) = CliHelpDialog::new()
        .inspect_err(|err| tracing::error!("cannot create the command line help dialog: {err}"))
    else {
        return;
    };

    dialog.set_text(crate::help_text(&ui.tr.borrow()).into());
    dialog.on_closed(closer(&dialog, ui));

    present(ui, &ui.cli_help_dialog, dialog);
}

/// Show what an update check found.
///
/// Only a check the user asked for reports the quiet outcomes - the checker
/// does not even fill the slot for an automatic "nothing new".
fn poll_update(ui: &Rc<Ui>) {
    let report = ui.update_slot.lock().ok().and_then(|mut slot| slot.take());
    let Some(report) = report else { return };

    if let Some(info) = report.update {
        open_update(ui, &info);
        return;
    }

    // Everything below is a toast: neither "up to date" nor a failed check is
    // worth a window someone has to dismiss.
    let Some(window) = ui.main.borrow().as_ref().and_then(|w| w.upgrade()) else {
        return;
    };
    match report.error {
        Some(err) => {
            tracing::warn!("update check failed: {err}");
            toast(&window, &ui.tr.borrow().i18n("update_check_failed"), true);
        }
        None => toast(&window, &ui.tr.borrow().i18n("no_update_available"), false),
    }
}

/// The one-time "shall I encrypt the settings database?" question.
///
/// Either answer records `database.encryption_prompted`, so it is asked once
/// per profile and never again; Preferences > Database is where it changes
/// afterwards. Recorded even when the conversion then fails - being asked the
/// same question on every start would be the worse outcome of the two.
/// Ask whether a new portable copy should start from the ordinary profile in
/// `from` rather than an empty one. `here` is where the portable profile goes.
///
/// Runs before the main window - before any `Ui` exists - on an event loop of
/// its own, which returns when the dialog closes. So the translations are
/// wired straight to `tr`, and the few strings the dialog uses are looked up
/// now: the closure has to own what it answers with.
///
/// Closing the window without choosing is "start fresh": it is the answer
/// that changes nothing, and the question does not come back either way.
pub fn ask_profile_copy(tr: &Translator, here: &std::path::Path, from: &std::path::Path) -> bool {
    // First, before the component exists: creating it is what picks Slint's
    // backend, and this runs before `run` would have picked it. Without this
    // the question - and every window after it, which inherits the choice -
    // came up on the GPU renderer the rest of the app deliberately avoids.
    select_default_renderer(None);
    let dialog = match ConfirmDialog::new() {
        Ok(d) => d,
        Err(err) => {
            tracing::error!("cannot show the profile question ({err}); starting with a new profile");
            return false;
        }
    };

    let mut strings: HashMap<&'static str, SharedString> =
        ["portable_copy_title", "portable_copy_yes", "portable_copy_no"]
            .into_iter()
            .map(|key| (key, ui_string(tr, key)))
            .collect();
    strings.insert(
        "portable_copy_body",
        tr.i18n_args(
            "portable_copy_body",
            &[&here.display().to_string(), &from.display().to_string()],
        )
        .into(),
    );
    dialog
        .global::<L>()
        .on_s(move |_revision, key| strings.get(key.as_str()).cloned().unwrap_or_default());
    dialog.set_title_key("portable_copy_title".into());
    dialog.set_heading("portable_copy_title".into());
    dialog.set_body("portable_copy_body".into());
    dialog.set_no_text("portable_copy_no".into());
    dialog.set_yes_text("portable_copy_yes".into());
    dialog.set_fixed_width(520.0);

    let answer = Rc::new(Cell::new(false));
    {
        let (answer, weak) = (answer.clone(), dialog.as_weak());
        dialog.on_chosen(move |copy| {
            answer.set(copy);
            if let Some(d) = weak.upgrade() {
                let _ = d.hide();
            }
        });
    }

    if let Err(err) = dialog.run() {
        tracing::error!("the profile question could not be shown ({err}); starting with a new profile");
        return false;
    }
    answer.get()
}

/// Rename a torrent, and optionally its folder. See [`Session::rename`] and
/// [`Session::rename_folder`].
fn open_rename(ui: &Rc<Ui>, hash: &str) {
    let Some(old_name) = ui.rows.borrow().iter().find(|r| r.info_hash == hash).map(|r| r.name.clone())
    else {
        return;
    };
    let Ok(dialog) = RenameDialog::new()
        .inspect_err(|err| tracing::error!("cannot create the rename dialog: {err}"))
    else {
        return;
    };
    dialog.set_new_name(old_name.clone().into());
    dialog.set_can_rename_folder(ui.session.rename_folder_target(hash).is_some());

    let (weak, u, hash) = (dialog.as_weak(), ui.clone(), hash.to_owned());
    dialog.on_accepted(move || {
        let Some(d) = weak.upgrade() else { return };
        let name = d.get_new_name().trim().to_owned();
        if name.is_empty() {
            return;
        }
        let folder = d.get_rename_folder();
        dismiss(&u, &d);
        // The folder first: whether it is the torrent's own is judged partly
        // by the name it is shown under, which is about to change.
        let moved = folder.then(|| u.session.rename_folder(&hash, &name, false));
        u.session.rename(&hash, &name);
        if let Some(Err(err)) = moved {
            tracing::warn!("renaming the folder of {hash} failed: {err}");
            ask_keep_rename(&u, &hash, &old_name, &err);
        }
    });
    dialog.on_cancelled(closer(&dialog, ui));
    present(ui, &ui.rename_dialog, dialog);
}

/// The renderer was changed in Preferences, and is only picked at start-up:
/// restart now, keep the change for the next start, or take it back.
fn ask_restart(ui: &Rc<Ui>, renderer_before: &str) {
    let Ok(dialog) = ConfirmDialog::new()
        .inspect_err(|e| tracing::error!("cannot create the restart question: {e}"))
    else {
        return;
    };
    dialog.set_title_key("renderer_restart_title".into());
    dialog.set_heading("renderer_restart_title".into());
    dialog.set_body("renderer_restart_body".into());
    dialog.set_other_text("cancel".into());
    dialog.set_no_text("database_not_now".into());
    dialog.set_yes_text("renderer_restart_now".into());
    let (weak, u) = (dialog.as_weak(), ui.clone());
    dialog.on_chosen(move |now| {
        if let Some(d) = weak.upgrade() {
            dismiss(&u, &d);
        }
        if now {
            // main.rs starts the new copy once this one has shut down.
            RESTART.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = slint::quit_event_loop();
        }
    });
    let (weak, u, before) = (dialog.as_weak(), ui.clone(), renderer_before.to_owned());
    dialog.on_other(move || {
        u.cfg.set("ui.renderer", &before);
        if let Some(d) = weak.upgrade() {
            dismiss(&u, &d);
        }
    });
    present(ui, &ui.restart_prompt, dialog);
}

/// The folder would not rename: say why, and keep the new name or go back.
fn ask_keep_rename(ui: &Rc<Ui>, hash: &str, old_name: &str, err: &str) {
    let Ok(dialog) = ConfirmDialog::new()
        .inspect_err(|e| tracing::error!("cannot create the rename question: {e}"))
    else {
        return;
    };
    dialog.set_title_key("rename_torrent".into());
    dialog.set_heading("rename_folder_failed".into());
    dialog.set_body("rename_folder_failed_body".into());
    dialog.set_detail(err.into());
    dialog.set_no_text("rename_revert".into());
    dialog.set_yes_text("rename_keep".into());
    let (weak, u, hash, old_name) = (dialog.as_weak(), ui.clone(), hash.to_owned(), old_name.to_owned());
    dialog.on_chosen(move |keep| {
        if !keep {
            u.session.rename(&hash, &old_name);
        }
        if let Some(d) = weak.upgrade() {
            dismiss(&u, &d);
        }
    });
    present(ui, &ui.rename_prompt, dialog);
}

fn open_db_prompt(ui: &Rc<Ui>) {
    let Ok(dialog) = ConfirmDialog::new()
        .inspect_err(|err| tracing::error!("cannot create the database prompt: {err}"))
    else {
        return;
    };
    dialog.set_title_key("database_encryption".into());
    dialog.set_heading("database_prompt_title".into());
    dialog.set_body("database_prompt_body".into());
    dialog.set_no_text("database_not_now".into());
    dialog.set_yes_text("database_encrypt".into());

    {
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_chosen(move |encrypt| {
            u.cfg.set("database.encryption_prompted", &true);
            if encrypt
                && let Some(err) = set_db_encryption(&u, true)
                && let Some(window) = u.main.borrow().as_ref().and_then(|w| w.upgrade())
            {
                toast(&window, &err, true);
            }
            if let Some(d) = weak.upgrade() {
                dismiss(&u, &d);
            }
        });
    }

    present(ui, &ui.db_prompt, dialog);
}

/// The "a new version is available" window.
fn open_update(ui: &Rc<Ui>, info: &crate::updatechecker::UpdateInfo) {
    // Rebuilt rather than re-shown: unlike the other dialogs this one carries
    // the version it was opened for, and a second check can find a different
    // one.
    let Ok(dialog) = UpdateDialog::new()
        .inspect_err(|err| tracing::error!("cannot create the update dialog: {err}"))
    else {
        return;
    };

    dialog.set_new_version(info.version.as_str().into());
    dialog.set_current_version(crate::buildinfo::version().into());

    {
        let url = info.url.clone();
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_download(move || {
            utils::open_target(&url);
            if let Some(d) = weak.upgrade() {
                dismiss(&u, &d);
            }
        });
    }
    {
        // Recorded so the startup check stops raising this one. A check asked
        // for from the menu ignores it again.
        let version = info.version.clone();
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_ignore(move || {
            u.cfg.set("update_checks.ignored_version", &version);
            if let Some(d) = weak.upgrade() {
                dismiss(&u, &d);
            }
        });
    }
    dialog.on_closed(closer(&dialog, ui));

    present(ui, &ui.update_dialog, dialog);
}

/// Piece sizes offered by the Create dialog, and the values behind them.
/// `None` is "let the builder choose from the total size".
const PIECE_LENGTHS: [(&str, Option<u32>); 7] = [
    ("piece_size_auto", None),
    ("64 KB", Some(64 * 1024)),
    ("128 KB", Some(128 * 1024)),
    ("256 KB", Some(256 * 1024)),
    ("512 KB", Some(512 * 1024)),
    ("1 MB", Some(1024 * 1024)),
    ("2 MB", Some(2 * 1024 * 1024)),
];

/// Open the torrent-creation dialog (v1, v2 or hybrid, with tracker, comment
/// and private options).
fn open_create_torrent(ui: &Rc<Ui>) {
    if let Some(existing) = ui.create_dialog.borrow().as_ref() {
        let _ = existing.show();
        return;
    }

    let Ok(dialog) = CreateTorrentDialog::new()
        .inspect_err(|err| tracing::error!("cannot create the create-torrent dialog: {err}"))
    else {
        return;
    };

    dialog.set_piece_lengths(ModelRc::new(VecModel::from(
        PIECE_LENGTHS
            .iter()
            .map(|(label, _)| {
                // Only the first entry is a word; "64 KB" and friends are the
                // same everywhere and are left alone.
                SharedString::from(if *label == "piece_size_auto" {
                    ui.tr.borrow().i18n(label)
                } else {
                    label.to_string()
                })
            })
            .collect::<Vec<_>>(),
    )));
    dialog.set_versions(ModelRc::new(VecModel::from(
        ["v1", "v2", &ui.tr.borrow().i18n("torrent_version_hybrid")]
            .iter()
            .map(|v| SharedString::from(*v))
            .collect::<Vec<_>>(),
    )));

    dialog.on_pick_file(browse_file(&dialog, ui, "source_file", &[], CreateTorrentDialog::set_source));
    dialog.on_pick_folder(browse(&dialog, ui, "source_folder", CreateTorrentDialog::set_source));
    {
        let (weak, u) = (dialog.as_weak(), ui.clone());
        dialog.on_accepted(move || {
            let Some(d) = weak.upgrade() else { return };

            let source = std::path::PathBuf::from(d.get_source().to_string());
            if !source.exists() {
                d.set_status(
                    u.tr
                        .borrow()
                        .i18n1("status_source_does_not_exist", &source.display().to_string())
                        .into(),
                );
                return;
            }

            // Where to write it. Asking now rather than after hashing: a
            // multi-minute run that then pops a Save dialog is a good way to
            // lose the result to an idle timeout.
            let default_name = source
                .file_name()
                .map(|n| format!("{}.torrent", n.to_string_lossy()))
                .unwrap_or_else(|| String::from("torrent.torrent"));
            let picker = rfd::FileDialog::new()
                .set_title(u.tr.borrow().i18n("save_torrent_as"))
                .set_file_name(&default_name)
                .add_filter(u.tr.borrow().i18n("torrent_file_s"), &["torrent"]);
            let Some(output) = ask(picker, |p| p.save_file()) else {
                return; // cancelled at the save prompt
            };

            let input = crate::bittorrent::torrent_create::CreateInput {
                source: source.clone(),
                trackers: d
                    .get_trackers()
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(str::to_string)
                    .collect(),
                comment: d.get_comment().to_string(),
                private: d.get_private(),
                piece_length: PIECE_LENGTHS
                    .get(d.get_piece_length_index().max(0) as usize)
                    .and_then(|(_, v)| *v),
                version: crate::bittorrent::torrent_create::TorrentVersion::from_index(
                    d.get_version_index().max(0) as usize,
                ),
            };
            let add_to_session = d.get_add_to_session();

            d.set_busy(true);
            d.set_status(u.tr.borrow().i18n("status_hashing").into());
            // Runs on the session runtime and reports back through the slot,
            // which the refresh tick drains - hashing a large folder takes far
            // too long to block the UI thread on.
            let slot = u.create_slot.clone();
            u.session.create_torrent(input, output, move |result| {
                *slot.lock().unwrap() = Some((result, source, add_to_session));
            });
        });
    }
    dialog.on_cancelled(closer(&dialog, ui));

    present(ui, &ui.create_dialog, dialog);
}

/// Drain a finished create-torrent run. Called from the refresh tick.
fn poll_create_torrent(ui: &Rc<Ui>) {
    let outcome = ui.create_slot.lock().ok().and_then(|mut slot| slot.take());
    let Some((outcome, source, add_to_session)) = outcome else { return };

    match outcome {
        Ok(bytes) => {
            if add_to_session {
                // Where the source data already lives, so the new torrent
                // seeds in place instead of re-downloading it.
                let save_path = crate::bittorrent::torrent_create::seed_from(&source, &bytes)
                    .map(|p| p.to_string_lossy().into_owned());
                ui.session.add_torrent(
                    AddTorrentSource::TorrentFileBytes(bytes),
                    AddParams { save_path, start_torrent: true, ..Default::default() },
                );
            }
            tracing::info!(
                "created torrent: {}",
                source.file_name().unwrap_or_default().to_string_lossy()
            );
            if let Some(d) = ui.create_dialog.borrow().as_ref() {
                d.set_busy(false);
                d.set_status(SharedString::new());
                dismiss(ui, d);
            }
        }
        Err(err) => {
            tracing::error!("create torrent failed: {err}");
            // Left open with the error showing, so the settings that produced
            // it are still there to correct.
            if let Some(d) = ui.create_dialog.borrow().as_ref() {
                d.set_busy(false);
                d.set_status(err.as_str().into());
            }
        }
    }
}

/// Resolve a Filters/Labels menu index to an entry.
///
/// Both menus lead with "None", so index 0 clears the filter and index n+1 is
/// entry n. Out-of-range indices clear too rather than panicking: the menu is
/// rebuilt from the database, which Preferences can change underneath it.
fn menu_pick<T>(index: i32, entries: &[T]) -> Option<&T> {
    usize::try_from(index)
        .ok()?
        .checked_sub(1)
        .and_then(|i| entries.get(i))
}

/// Build the model behind a Filters/Labels menu: "None" first, then the
/// entries. The tick on the active one is the markup's.
fn menu_model(names: impl Iterator<Item = String>, none: &str) -> ModelRc<SharedString> {
    let titles = std::iter::once(none.to_string()).chain(names).map(SharedString::from);
    ModelRc::new(VecModel::from(titles.collect::<Vec<_>>()))
}

/// How many one-second samples the toolbar chart keeps: one minute of history.
///
/// Also the chart's viewbox width, so one sample is one unit across and the
/// path builder never has to know the widget's pixel size.
const SPARK_SAMPLES: usize = 60;

/// The chart's viewbox, in its own units. Paths are built in these and Slint
/// scales them to whatever pixel size the toolbar gives the widget, so the
/// same path fills a 48px chart and a 320px one.
const SPARK_HEIGHT: i64 = 100;
const SPARK_WIDTH: f64 = 60.0;

/// A filled area path for one series, oldest sample at the left.
///
/// Empty until there are two points: a one-point area is a vertical line,
/// which reads as a spike that did not happen.
///
/// The samples are spread across the FULL width however many there are, rather
/// than each taking a fixed slice and leaving the rest blank. The trade-off is
/// that during the first minute a sample slides leftward as newer ones arrive,
/// so the time axis is only settled once the buffer is full - which is the
/// better bargain for a chart this size, because the alternative is a widget
/// that is mostly empty space exactly when someone has just opened the app and
/// is looking at it.
///
/// `peak` is the value that reaches the top. Each chart passes its own, so
/// each fills its own height; see the comment at the call site.
fn spark_path(values: &[i64], peak: i64) -> String {
    if values.len() < 2 {
        return String::new();
    }

    let peak = peak.max(1);
    let last = (values.len() - 1) as f64;
    let x_of = |i: usize| (i as f64) * SPARK_WIDTH / last;

    let mut path = String::with_capacity(values.len() * 14 + 24);
    path.push_str(&format!("M 0 {SPARK_HEIGHT}"));
    for (i, value) in values.iter().enumerate() {
        let scaled = (value.max(&0) * SPARK_HEIGHT) / peak;
        let y = SPARK_HEIGHT - scaled.clamp(0, SPARK_HEIGHT);
        path.push_str(&format!(" L {:.2} {y}", x_of(i)));
    }
    // Back down to the baseline and closed, so the area under the line fills.
    path.push_str(&format!(" L {SPARK_WIDTH:.2} {SPARK_HEIGHT} Z"));
    path
}

/// Populate the Filters and Labels menus from the database and wire the PQL
/// console.
///
/// Both menus lead with "None", so index 0 clears and index n+1 is entry n -
/// the same shape the Win32 menus use.
fn wire_filters(window: &MainWindow, ui: &Rc<Ui>, model: &Rc<VecModel<Row>>) {
    let none = ui.tr.borrow().i18n("none");
    window.set_filter_names(menu_model(ui.cfg.get_filters().into_iter().map(|f| f.name), &none));
    window.set_label_names(menu_model(ui.cfg.get_labels().into_iter().map(|l| l.name), &none));

    // The toolbar charts' widths, restored the way the dialog splitters are.
    //
    // Range-checked rather than trusted: a stored width wider than the window
    // would push the toolbar buttons off the edge, and one of a few pixels
    // would leave nothing to grab to put it back. The bounds are the same ones
    // the drag itself clamps to.
    for (key, apply) in [
        ("ui.chart_down_width", MainWindow::set_chart_down_width as fn(&MainWindow, f32)),
        ("ui.chart_up_width", MainWindow::set_chart_up_width as fn(&MainWindow, f32)),
    ] {
        if let Some(w) = saved_len(&ui.cfg, key, 48.0..=320.0) {
            apply(window, w);
        }
    }
    {
        // One handler for both charts; the key says which. Fired when a drag
        // ends and on a double-click reset, never on a mouse move - this is a
        // database write and `moved` runs per mouse event.
        let u = ui.clone();
        window.on_chart_width_done(move |key, w| {
            u.cfg.set_persistent(key.as_str(), &w.to_string());
        });
    }

    // The three View toggles are restored here and written back through one
    // callback, so a restart comes up the way it was left.
    window.set_show_console(ui.cfg.get_bool("ui.show_console_input"));
    window.set_show_details(ui.cfg.get_bool("ui.show_details_panel"));
    window.set_show_status(ui.cfg.get_bool("ui.show_status_bar"));

    // The two splitter positions, in logical pixels. Free-form persistent
    // state rather than a `setting` row: these are window geometry, which is
    // what the persistent_object table is for (it already holds
    // ui.close_action), and they have no place in a Preferences dialog.
    //
    // Anything unparseable or absurd falls back to the markup's default. A
    // saved height taller than the screen would otherwise be unrecoverable
    // without editing the database, since the panel it sizes is the thing you
    // would need to reach.
    if let Some(h) = saved_len(&ui.cfg, "ui.details_height", 120.0..=4000.0) {
        window.set_details_height(h);
    }
    if let Some(w) = saved_len(&ui.cfg, "ui.details_split", 200.0..=4000.0) {
        window.set_details_split(w);
    }

    {
        let u = ui.clone();
        window.on_panel_resized(move |height, split| {
            u.cfg.set_persistent("ui.details_height", &height.to_string());
            u.cfg.set_persistent("ui.details_split", &split.to_string());
        });
    }
    {
        let u = ui.clone();
        window.on_view_toggled(move |key, shown| u.cfg.set(key.as_str(), &shown));
    }

    window.set_theme_id(
        ui.cfg
            .get_string("theme_id")
            .unwrap_or_else(|| String::from("system"))
            .into(),
    );
    {
        let (w, u) = (window.as_weak(), ui.clone());
        window.on_pick_theme(move |theme_id| {
            u.cfg.set("theme_id", &theme_id.to_string());
            if let Some(window) = w.upgrade() {
                modal::theme_title_bar(&window, &theme_id);
                window.set_theme_id(theme_id);
            }
        });
    }

    {
        let (w, u, m) = (window.as_weak(), ui.clone(), model.clone());
        window.on_pick_filter(move |index| {
            // Re-read rather than capturing the list: Preferences can change
            // the filters while the window is open.
            let filters = u.cfg.get_filters();
            *u.active_filter.borrow_mut() = menu_pick(index, &filters).and_then(|f| {
                match crate::ui::filters::TorrentFilter::parse(&f.filter) {
                    Ok(parsed) => Some(parsed),
                    // A saved filter that no longer parses should not
                    // silently hide every torrent.
                    Err(err) => {
                        tracing::error!("filter '{}' does not parse: {err}", f.name);
                        None
                    }
                }
            });
            // Refresh now rather than waiting for the tick: a filter that only
            // takes effect a second after the click reads as a dead menu. The
            // names are re-read too, so ones Preferences added show up.
            if let Some(window) = w.upgrade() {
                window.set_filter_names(menu_model(
                    filters.into_iter().map(|f| f.name),
                    &u.tr.borrow().i18n("none"),
                ));
                refresh(&window, &u, &m);
            }
        });
    }

    {
        let (u, m3, w3) = (ui.clone(), model.clone(), window.as_weak());
        window.on_set_torrent_ratio(move |index| {
            let limit = preset(index, &RATIO_PRESETS, 0.0);
            for_targets(&w3, &u, &m3, |hash| u.session.set_ratio_limit(hash, limit));
        });
    }

    {
        let (u, m3, w3) = (ui.clone(), model.clone(), window.as_weak());
        window.on_set_torrent_seed_time(move |index| {
            let limit = preset(index, &SEED_TIME_PRESETS, 0);
            for_targets(&w3, &u, &m3, |hash| u.session.set_seed_time_limit(hash, limit));
        });
    }

    {
        // Toggling a tag leaves the menu open, so several can be set in one go
        // - which means this has to update the ticks itself rather than waiting
        // for the menu to be reopened.
        let (u, w3) = (ui.clone(), window.as_weak());
        window.on_toggle_tag(move |index| {
            let Some(window) = w3.upgrade() else { return };
            let tags = u.cfg.get_tags();
            let Some(tag) = tags.get(index.max(0) as usize) else {
                return;
            };
            let selected = u.targets();
            // The click means "make them all agree", and the direction is the
            // opposite of what the tick currently shows.
            let all_have = all_tagged(&u.cfg, &selected, tag.id);
            for hash in &selected {
                if all_have {
                    u.cfg.remove_tag(hash, tag.id);
                } else {
                    u.cfg.add_tag(hash, tag.id);
                }
            }
            let on: Vec<bool> = tags
                .iter()
                .map(|t| {
                    if t.id == tag.id {
                        !all_have
                    } else {
                        all_tagged(&u.cfg, &selected, t.id)
                    }
                })
                .collect();
            window.set_ctx_tag_on(ModelRc::new(VecModel::from(on)));
        });
    }

    // Assigning a label from the context menu. Index 0 is "None", which
    // clears it - the same shape the filter and label menus use.
    {
        let (u, m3, w3) = (ui.clone(), model.clone(), window.as_weak());
        window.on_assign_label(move |index| {
            let labels = u.cfg.get_labels();
            let label_id = menu_pick(index, &labels).map(|l| l.id);
            for_targets(&w3, &u, &m3, |hash| u.session.set_label(hash, label_id));
        });
    }

    {
        let (w, u, m) = (window.as_weak(), ui.clone(), model.clone());
        window.on_pick_label(move |index| {
            let labels = u.cfg.get_labels();
            *u.active_label.borrow_mut() = menu_pick(index, &labels).map(|l| l.id);
            if let Some(window) = w.upgrade() {
                window.set_label_names(menu_model(
                    labels.into_iter().map(|l| l.name),
                    &u.tr.borrow().i18n("none"),
                ));
                refresh(&window, &u, &m);
            }
        });
    }

    {
        // The titles are filled by the plugin host through
        // `pluginwindow::install`; these two answer the bar as it is used.
        // A plugin's item on a file's context menu. The hash comes from the
        // panel rather than the menu: the popup outlives the row that opened
        // it, so the row cannot be trusted to still be the selected torrent by
        // the time this fires.
        {
            let weak = window.as_weak();
            window.on_file_menu_activated(move |plugin, id, index, name| {
                let Some(w) = weak.upgrade() else { return };
                let hash = w.get_d_hash().to_string();
                if hash.is_empty() {
                    return;
                }
                crate::plugins::ui::post(crate::plugins::ui::UiEvent::FileMenu {
                    plugin: plugin.to_string(),
                    id: id.to_string(),
                    hash,
                    index: index as i64,
                    name: name.to_string(),
                });
            });
        }

        // A plugin's item on the torrent list's context menu: every selected
        // torrent goes with it.
        {
            let u = ui.clone();
            window.on_torrent_menu_activated(move |plugin, id| {
                let hashes = u.targets();
                if hashes.is_empty() {
                    return;
                }
                crate::plugins::ui::post(crate::plugins::ui::UiEvent::TorrentMenu {
                    plugin: plugin.to_string(),
                    id: id.to_string(),
                    hashes,
                });
            });
        }

        {
            let u = ui.clone();
            window.on_open_search(move || searchwindow::open(&u));
        }

        window.on_open_plugin_menu(pluginwindow::fill_menu);
        window.on_activate_plugin_menu(|id| pluginwindow::activate_menu(&id));
    }

    {
        let (w, u, m) = (window.as_weak(), ui.clone(), model.clone());
        window.on_console_changed(move |text| {
            let text = text.trim().to_string();
            let (filter, valid) = if text.is_empty() {
                (None, true)
            } else {
                match crate::ui::filters::TorrentFilter::parse(&text) {
                    Ok(parsed) => (Some(parsed), true),
                    // Half-typed expressions are the normal state while
                    // someone types, so the previous filter stays in force and
                    // only the prompt colour says it is not valid yet.
                    // Keep the last good filter in force; only the prompt colour changes.
                    Err(_) => ((*u.console_filter.borrow()).clone(), false),
                }
            };
            *u.console_filter.borrow_mut() = filter;
            if let Some(window) = w.upgrade() {
                window.set_console_valid(valid);
                refresh(&window, &u, &m);
            }
        });
    }
}

#[cfg(test)]
mod filter_tests {
    use super::menu_pick;

    /// The leading "None" entry makes every index off by one, which is exactly
    /// the kind of thing that silently picks the wrong filter.
    #[test]
    fn menu_index_skips_the_none_entry() {
        let entries = ["Downloading", "Uploading", "Big"];
        assert_eq!(
            menu_pick(0, &entries),
            None,
            "0 is None, not the first entry"
        );
        assert_eq!(menu_pick(1, &entries), Some(&"Downloading"));
        assert_eq!(menu_pick(3, &entries), Some(&"Big"));
        // Past the end and negative both clear rather than panic - the menu is
        // rebuilt from the database and can shrink between build and click.
        assert_eq!(menu_pick(4, &entries), None);
        assert_eq!(menu_pick(-1, &entries), None);
        assert_eq!(menu_pick(1, &[] as &[&str]), None);
    }
}

/// The "ask" branch of the close preference: exit, or minimise to the tray?
///
/// Non-modal, like every other dialog here: the choice arrives through the
/// callbacks rather than a blocking return, so the window stays alive until
/// one of them fires.
fn ask_on_close(window: &MainWindow, ui: &Rc<Ui>) {
    if let Some(existing) = ui.close_prompt.borrow().as_ref() {
        let _ = existing.show();
        return;
    }

    // The confirmation dialog, worded for this: exit is the second action,
    // minimising the safe first one.
    let dialog = match RemoveDialog::new() {
        Ok(d) => d,
        Err(err) => {
            // Without a prompt the safe answer is to keep running: the tray
            // icon is there, and nothing is lost by not exiting.
            tracing::error!("cannot create the close prompt: {err}");
            return;
        }
    };

    {
        // ui_string, as the markup's L.s would: "&Exit" loses its marker.
        let tr = ui.tr.borrow();
        dialog.set_window_title("NanoTorrent".into());
        dialog.set_subject(ui_string(&tr, "close_prompt_body"));
        dialog.set_remember_text(ui_string(&tr, "close_remember"));
        dialog.set_primary_text(ui_string(&tr, "close_minimize"));
        dialog.set_secondary_text(ui_string(&tr, "amp_exit"));
    }

    {
        let (weak, u, w) = (dialog.as_weak(), ui.clone(), window.as_weak());
        dialog.on_chosen(move |exit, remember| {
            let Some(d) = weak.upgrade() else { return };
            if remember {
                u.cfg
                    .set_persistent("ui.close_action", if exit { "exit" } else { "minimize" });
            }
            dismiss(&u, &d);
            if exit {
                let _ = slint::quit_event_loop();
            } else if let Some(window) = w.upgrade() {
                let _ = window.hide();
            }
        });
    }
    dialog.on_cancelled(closer(&dialog, ui));

    present(ui, &ui.close_prompt, dialog);
}

/// Hide a minimised window into the tray, when both settings ask for it.
///
/// Slint raises no minimise event, so the refresh tick polls for it instead.
/// The delay is under a second and the window is already off the screen by
/// then, so nothing visible happens late.
fn poll_minimize_to_tray(window: &MainWindow, ui: &Rc<Ui>) {
    let handle = window.window();
    if handle.is_minimized()
        && handle.is_visible()
        && ui.cfg.get_bool("minimize_to_notification_area")
        && ui.cfg.get_bool("show_in_notification_area")
    {
        // Un-minimize first: a window hidden while minimised comes back
        // minimised, so restoring from the tray would appear to do nothing.
        handle.set_minimized(false);
        let _ = window.hide();
    }
}

#[cfg(test)]
mod file_tree_tests {
    use super::{HashSet, TreeRow, file_tree, prune};

    /// `(index, depth, name, path)` for every row, which is the whole of a
    /// TreeRow and reads in a test far better than four assertions do.
    fn shape<'a>(rows: &'a [TreeRow<'a>]) -> Vec<(Option<usize>, usize, &'a str, &'a str)> {
        rows.iter()
            .map(|r| (r.index, r.depth, r.name, r.path.as_str()))
            .collect()
    }

    fn shut(paths: &[&str]) -> HashSet<String> {
        paths.iter().map(|p| (*p).to_owned()).collect()
    }

    /// Draw the rows the way the markup draws them, so the connector maths can
    /// be checked as the picture it is supposed to produce rather than as a
    /// column of integers. ASCII stands in for the box-drawing glyphs.
    fn art(rows: &[TreeRow<'_>]) -> String {
        rows.iter()
            .map(|r| {
                let mut line = String::new();
                for level in 0..r.depth {
                    if level + 1 == r.depth {
                        line.push_str(if r.last { "`- " } else { "|- " });
                    } else if r.guides & (1 << level) != 0 {
                        line.push_str("|  ");
                    } else {
                        line.push_str("   ");
                    }
                }
                line.push_str(r.name);
                line
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    const SHOW: [&str; 4] = [
        "Season 1/ep01.mkv",
        "Season 1/subs/en.srt",
        "Season 2/ep01.mkv",
        "readme.txt",
    ];

    /// Folder rows carry no index; files carry their real index into the
    /// torrent's file list. That mapping drives the include checkboxes, so
    /// getting it wrong toggles the wrong file.
    ///
    /// A folder's `path` is its full path, not its leaf - see the two `subs`
    /// folders in the next test.
    #[test]
    fn nested_paths_become_indented_rows() {
        assert_eq!(
            shape(&file_tree(SHOW.iter().copied())),
            vec![
                // Root-level files first: the empty path sorts before any
                // named folder.
                (Some(3), 0, "readme.txt", ""),
                (None, 0, "Season 1", "Season 1"),
                (Some(0), 1, "ep01.mkv", ""),
                (None, 1, "subs", "Season 1/subs"),
                (Some(1), 2, "en.srt", ""),
                (None, 0, "Season 2", "Season 2"),
                (Some(2), 1, "ep01.mkv", ""),
            ]
        );
    }

    /// The icon comes off the extension, case and all.
    #[test]
    fn an_extension_picks_the_icon() {
        use crate::ui::filetree::{FileKind, file_kind};
        for (name, want) in [
            ("The.Show.S01E01.1080p.mkv", FileKind::Video),
            ("01 - track.FLAC", FileKind::Audio),
            ("cover.JPG", FileKind::Image),
            ("scans.part1.rar", FileKind::Archive),
            ("disc.iso", FileKind::Disc),
            ("manual.pdf", FileKind::Document),
            ("The.Show.S01E01.en.srt", FileKind::Subtitle),
            ("setup.exe", FileKind::Program),
            ("config.json", FileKind::Code),
            ("data.bin.unknownext", FileKind::Generic),
        ] {
            assert_eq!(file_kind(name), want, "{name}");
        }
    }

    /// Three names that have no extension to speak of, and must not be matched
    /// on one: a dotfile is all "extension", a folder-ish name has no dot, and
    /// a name ending in a dot has an empty one.
    #[test]
    fn a_name_without_an_extension_stays_generic() {
        use crate::ui::filetree::{FileKind, file_kind};
        for name in ["README", ".gitignore", "trailing.", "no_dot_at_all"] {
            assert_eq!(file_kind(name), FileKind::Generic, "{name}");
        }
    }

    /// `.ts` is a transport stream in a torrent, not TypeScript. Worth pinning:
    /// it is the one extension in the table where the obvious reading is wrong.
    #[test]
    fn ts_is_video_here() {
        use crate::ui::filetree::{FileKind, file_kind};
        assert_eq!(file_kind("episode.ts"), FileKind::Video);
    }

    /// No image file may be both a window's icon and something that window
    /// draws.
    ///
    /// Slint loses the icon of every window shown after one that renders the
    /// file its own `icon` is bound to - the title bar falls back to the
    /// generic Windows one. It is not About-specific: About was simply the only
    /// window that drew its own icon. Shipped in v0.4.0, found by opening
    /// About, closing it and opening it again.
    ///
    /// Hence `res/about-logo.png`, which is `app-256.png`'s twin and exists to
    /// keep the two uses apart. A future tidy-up that "deduplicates" them
    /// fails here rather than in a title bar.
    #[test]
    fn no_window_draws_the_image_its_own_icon_comes_from() {
        use std::collections::BTreeSet;

        // Every .slint in this directory, so a new window is covered the day
        // it is added rather than the day someone remembers this test.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ui_slint");
        let files: Vec<_> = std::fs::read_dir(&dir)
            .expect("src/ui_slint is readable")
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("slint"))
            .collect();
        assert!(files.len() >= 10, "found only {} .slint files", files.len());

        let url_in = |line: &str| -> Option<String> {
            let at = line.find("@image-url(\"")? + "@image-url(\"".len();
            let rest = &line[at..];
            Some(rest[..rest.find('"')?].to_owned())
        };

        let mut icons: BTreeSet<String> = BTreeSet::new();
        let mut drawn: BTreeSet<String> = BTreeSet::new();
        for path in &files {
            let text = std::fs::read_to_string(path).expect("readable");
            for line in text.lines() {
                let line = line.trim();
                if let Some(url) = url_in(line) {
                    if line.starts_with("icon:") {
                        icons.insert(url);
                    } else if line.starts_with("source:") {
                        drawn.insert(url);
                    }
                }
            }
        }

        assert!(!icons.is_empty(), "no window icons found - did the syntax change?");
        assert!(!drawn.is_empty(), "no drawn images found - did the syntax change?");

        let both: Vec<_> = icons.intersection(&drawn).collect();
        assert!(
            both.is_empty(),
            "these files are used as a window icon AND drawn in a window, which \
             costs every later window its icon: {both:?}"
        );
    }

    /// The discriminants cross into the markup as plain ints, so they are not
    /// free to be renumbered on one side.
    #[test]
    fn the_kind_numbering_matches_the_markup() {
        use crate::ui::filetree::FileKind;
        assert_eq!(
            [
                FileKind::Generic as i32,
                FileKind::Video as i32,
                FileKind::Audio as i32,
                FileKind::Image as i32,
                FileKind::Archive as i32,
                FileKind::Disc as i32,
                FileKind::Document as i32,
                FileKind::Subtitle as i32,
                FileKind::Program as i32,
                FileKind::Code as i32,
            ],
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]
        );
        // Every one of those numbers is drawn by FileGlyph in app.slint.
        //
        // The next character must not be a digit, or looking for kind 5 would
        // be satisfied by a branch on 55 - and the generic sheet is written
        // `== 0 || root.kind == 6`, so it cannot simply demand a trailing `:`.
        let markup = include_str!("app.slint");
        let draws = |kind: i32| {
            let needle = format!("root.kind == {kind}");
            markup.match_indices(&needle).any(|(at, _)| {
                markup[at + needle.len()..]
                    .chars()
                    .next()
                    .is_none_or(|c| !c.is_ascii_digit())
            })
        };
        for kind in 0..=9 {
            assert!(draws(kind), "FileGlyph draws nothing for kind {kind}");
        }
    }

    /// The web interface gets each file's kind from the server, by name
    /// (`crate::ui::filetree`), and draws it from its own `GLYPHS` table. A
    /// name the page has no glyph for would quietly fall back to the generic
    /// file, so every kind must be there - read from the shipped page.
    #[test]
    fn the_web_page_draws_every_file_kind() {
        use crate::ui::filetree::FileKind::*;

        let html = include_str!("../webui/index.html");
        let start = html.find("const GLYPHS = {").expect("no GLYPHS table in the page");
        let table = &html[start..];
        for kind in [Generic, Video, Audio, Image, Archive, Disc, Document, Subtitle, Program, Code] {
            let name = serde_json::to_value(kind).unwrap();
            let name = name.as_str().unwrap();
            assert!(table.contains(&format!("\n  {name}: [")), "GLYPHS has no {name}");
        }
    }

    /// The connectors, read back as the tree they draw.
    ///
    /// The line under `Season 1` carries on past `ep01.mkv` because `subs`
    /// follows it, and stops at `subs`, which is last. `en.srt` sits under a
    /// last child, so its column 0 is blank - a guide there would be a line
    /// hanging off the bottom of a folder that has nothing left in it.
    #[test]
    fn rows_carry_the_connectors_that_draw_the_tree() {
        // A joined array, not one literal: a `\`-continuation in a Rust string
        // swallows the next line's leading whitespace, which is precisely what
        // this test is measuring.
        assert_eq!(
            art(&file_tree(SHOW.iter().copied())),
            [
                "readme.txt",
                "Season 1",
                "|- ep01.mkv",
                "`- subs",
                "   `- en.srt",
                "Season 2",
                "`- ep01.mkv",
            ]
            .join("\n")
        );
    }

    /// The same tree one level deeper, where a guide has to pass through a
    /// folder that is NOT last and keep going.
    #[test]
    fn a_guide_runs_on_through_a_folder_with_more_to_come() {
        let paths = [
            "show/s1/e1.mkv",
            "show/s1/subs/en.srt",
            "show/s2/e1.mkv",
            "show/readme.txt",
        ];
        assert_eq!(
            art(&file_tree(paths.iter().copied())),
            [
                "show",
                "|- readme.txt",
                "|- s1",
                "|  |- e1.mkv",
                "|  `- subs",
                "|     `- en.srt",
                "`- s2",
                "   `- e1.mkv",
            ]
            .join("\n")
        );
    }

    /// Folding changes which rows are on screen, never the shape of the ones
    /// that remain: `connectors` runs on the whole tree, before `prune`.
    #[test]
    fn folding_does_not_disturb_the_connectors() {
        let rows = prune(file_tree(SHOW.iter().copied()), &shut(&["Season 1/subs"]));
        assert_eq!(
            art(&rows),
            [
                "readme.txt",
                "Season 1",
                "|- ep01.mkv",
                // Still the elbow it had with en.srt showing under it.
                "`- subs",
                "Season 2",
                "`- ep01.mkv",
            ]
            .join("\n")
        );
    }

    /// Two folders with the same NAME are two folders. Keying the fold on the
    /// leaf would shut both at once, which is the bug this path exists to stop.
    #[test]
    fn folders_are_keyed_by_their_whole_path() {
        let paths = ["a/subs/one.srt", "b/subs/two.srt"];
        let rows = file_tree(paths.iter().copied());
        let folders: Vec<&str> = rows
            .iter()
            .filter(|r| r.index.is_none())
            .map(|r| r.path.as_str())
            .collect();
        assert_eq!(folders, vec!["a", "a/subs", "b", "b/subs"]);

        let only_a = prune(rows, &shut(&["a/subs"]));
        assert_eq!(
            shape(&only_a),
            vec![
                (None, 0, "a", "a"),
                (None, 1, "subs", "a/subs"),
                // one.srt is gone; b's subs is untouched.
                (None, 0, "b", "b"),
                (None, 1, "subs", "b/subs"),
                (Some(1), 2, "two.srt", ""),
            ]
        );
    }

    /// A shut folder keeps its own row - it is what you click to get the rest
    /// back - and loses everything under it, however deep.
    #[test]
    fn a_shut_folder_hides_its_contents_and_nothing_else() {
        let rows = prune(file_tree(SHOW.iter().copied()), &shut(&["Season 1"]));
        assert_eq!(
            shape(&rows),
            vec![
                (Some(3), 0, "readme.txt", ""),
                (None, 0, "Season 1", "Season 1"),
                // ep01.mkv, subs and en.srt are all inside it, at two depths.
                (None, 0, "Season 2", "Season 2"),
                (Some(2), 1, "ep01.mkv", ""),
            ]
        );
    }

    /// Shutting an inner folder leaves its parent's other children alone.
    #[test]
    fn shutting_an_inner_folder_keeps_its_siblings() {
        let rows = prune(file_tree(SHOW.iter().copied()), &shut(&["Season 1/subs"]));
        assert_eq!(
            shape(&rows),
            vec![
                (Some(3), 0, "readme.txt", ""),
                (None, 0, "Season 1", "Season 1"),
                (Some(0), 1, "ep01.mkv", ""),
                (None, 1, "subs", "Season 1/subs"),
                (None, 0, "Season 2", "Season 2"),
                (Some(2), 1, "ep01.mkv", ""),
            ]
        );
    }

    /// Nothing shut is the list unchanged, and a path that is not a folder in
    /// this torrent hides nothing rather than eating the row after it.
    #[test]
    fn an_unknown_fold_changes_nothing() {
        let full = file_tree(SHOW.iter().copied());
        let all = shape(&full);

        let nothing_shut = prune(file_tree(SHOW.iter().copied()), &shut(&[]));
        assert_eq!(shape(&nothing_shut), all);

        let bad_keys = prune(
            file_tree(SHOW.iter().copied()),
            &shut(&["readme.txt", "nope"]),
        );
        assert_eq!(shape(&bad_keys), all, "a file's path is not a fold key");
    }

    /// A shared parent is emitted once, not repeated for every child folder.
    #[test]
    fn a_shared_parent_folder_is_not_repeated() {
        let paths = ["a/b/one.bin", "a/c/two.bin"];
        let folders: Vec<&str> = file_tree(paths.iter().copied())
            .into_iter()
            .filter(|r| r.index.is_none())
            .map(|r| r.name)
            .collect();
        assert_eq!(folders, vec!["a", "b", "c"]);
    }

    /// Windows-style separators appear in torrents made on Windows.
    #[test]
    fn backslash_separators_split_too() {
        assert_eq!(
            shape(&file_tree(["dir\\file.bin"].iter().copied())),
            vec![(None, 0, "dir", "dir"), (Some(0), 1, "file.bin", "")]
        );
    }

    /// A flat single-file torrent gets no folder rows at all.
    #[test]
    fn a_flat_torrent_has_no_folders() {
        assert_eq!(
            shape(&file_tree(["only.bin"].iter().copied())),
            vec![(Some(0), 0, "only.bin", "")]
        );
    }
}

#[cfg(test)]
mod ui_string_tests {
    use super::ui_string;
    use crate::ui::translator::Translator;

    fn tr() -> Translator {
        Translator::load(std::path::Path::new("does-not-exist"), "en-US")
    }

    /// Win32 puts `&` before the accelerator letter and `&&` where it wants a
    /// real ampersand. The drawn menus have no accelerators, so the first must
    /// vanish and the second must survive - getting this backwards showed a
    /// menu bar reading "&File &View &Help".
    #[test]
    fn ampersands_follow_the_win32_rules() {
        // "&Exit" -> "Exit"
        assert_eq!(ui_string(&tr(), "amp_exit"), "Exit");
        // "...files && magnet links" keeps one ampersand.
        let assoc = ui_string(&tr(), "set_default_associations");
        assert!(
            assoc.contains(" & "),
            "expected a literal ampersand: {assoc}"
        );
        assert!(!assoc.contains("&&"), "doubled ampersand survived: {assoc}");
    }

    /// The JSON is authored for Win32 controls and uses CRLF; Slint draws the
    /// stray CR as a box.
    #[test]
    fn crlf_becomes_lf() {
        let body = ui_string(&tr(), "close_prompt_body");
        assert!(body.contains('\n'));
        assert!(!body.contains('\r'), "CR survived: {body:?}");
    }
}

#[cfg(test)]
mod schedule_tests {
    #[test]
    fn only_a_whole_time_of_day_is_read() {
        use super::minutes_past_midnight as m;
        assert_eq!(m("00:00"), Some(0));
        assert_eq!(m(" 9:05 "), Some(545));
        assert_eq!(m("23:59"), Some(1439));
        for bad in ["1", "24:00", "12:60", "12:", "ab:cd", ""] {
            assert_eq!(m(bad), None, "{bad:?}");
        }
    }
}

#[cfg(test)]
mod column_tests {
    use super::{caption_width, columns};
    use crate::ui::translator::Translator;

    fn tr(locale: &str) -> Translator {
        Translator::load(std::path::Path::new("does-not-exist"), locale)
    }

    /// The total must be the sum of the widths. It used to be a hand-written
    /// constant and had drifted 100px short, which left the Label column
    /// outside the painted row background - it showed as a black gap.
    #[test]
    fn total_is_the_sum_of_the_widths() {
        for locale in ["en-US", "nl-NL", "ja-JP", "ru-RU"] {
            let (widths, titles, total) = columns(&tr(locale), 0, &Default::default());
            assert_eq!(widths.len(), super::COLUMNS[0].len(), "{locale}");
            assert_eq!(titles.len(), super::COLUMNS[0].len(), "{locale}");
            let sum: f32 = widths.iter().sum();
            assert!((total - sum).abs() < 0.01, "{locale}: {total} != {sum}");
        }
    }

    /// A column never shrinks below its designed width, however short the
    /// translated caption is.
    #[test]
    fn columns_never_go_below_their_designed_width() {
        let (widths, _, _) = columns(&tr("en-US"), 0, &Default::default());
        assert!(widths[0] >= 260.0, "Name column: {}", widths[0]);
        assert!(widths[1] >= 44.0, "# column: {}", widths[1]);
    }

    /// A caption longer than its designed width widens the column, which is
    /// the whole point: switching language must not clip a header.
    #[test]
    fn a_long_caption_widens_its_column() {
        // "Availability" is 90px by design and needs more than that at 13px.
        let (widths, titles, _) = columns(&tr("en-US"), 0, &Default::default());
        let i = titles.iter().position(|t| t == "Availability").unwrap();
        assert!(
            widths[i] > 90.0,
            "expected {} to widen past its 90px design, got {}",
            titles[i],
            widths[i]
        );
    }

    /// Full-width scripts advance about twice as far as Latin, so a CJK
    /// caption must not be measured as if it were the same length in Latin.
    #[test]
    fn wide_scripts_measure_wider() {
        assert!(
            caption_width("日本語") > caption_width("abc"),
            "CJK should measure wider than Latin of the same char count"
        );
        assert_eq!(caption_width(""), 0.0);
    }
}

#[cfg(test)]
mod web_settings_tests {
    use super::TLS_MODES;

    /// The stored values must match what webui::spawn parses, or a setting
    /// saved here reads back as something else entirely.
    #[test]
    fn tls_modes_match_the_server() {
        assert_eq!(TLS_MODES, ["self-signed", "custom", "off"]);
    }

    /// A password typed into the dialog must never reach the database. Only
    /// its Argon2 hash does, which is what the server compares against.
    #[test]
    fn passwords_are_stored_hashed() {
        let hash = crate::webui::Credentials::hash_password("hunter2").expect("hashes");
        assert!(hash.starts_with("$argon2"), "not an argon2 hash: {hash}");
        assert!(!hash.contains("hunter2"), "the password survived into the hash");

        // Salted, so the same password hashes differently every time - a
        // stored hash can never be matched back to the typed password.
        let again = crate::webui::Credentials::hash_password("hunter2").expect("hashes");
        assert_ne!(hash, again, "hashes are not salted");
    }
}

#[cfg(test)]
mod chart_tests {
    use super::*;

    /// The data vertices of a path, so the assertions below read as
    /// coordinates rather than as string matching.
    ///
    /// The last `L` is dropped: it is the closing return to the baseline that
    /// makes the area fill, not a sample.
    fn points(path: &str) -> Vec<(f64, i64)> {
        let mut all: Vec<(f64, i64)> = path
            .split(" L ")
            .skip(1)
            .filter_map(|part| {
                let part = part.trim_end_matches(" Z");
                let (x, y) = part.split_once(' ')?;
                Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
            })
            .collect();
        all.pop();
        all
    }

    /// One sample is not a shape. Drawing it would put a vertical line at the
    /// right edge, which reads as a spike that never happened.
    #[test]
    fn a_chart_needs_two_points_before_it_draws_anything() {
        assert_eq!(spark_path(&[], 100), "");
        assert_eq!(spark_path(&[42], 100), "");
        assert!(!spark_path(&[1, 2], 100).is_empty());
    }

    /// However many samples there are, they span the whole width - so the
    /// chart is never a mostly-empty box with a smear in one corner.
    #[test]
    fn any_number_of_samples_fills_the_width() {
        for count in [2_usize, 3, 17, SPARK_SAMPLES] {
            let xs: Vec<f64> = points(&spark_path(&vec![0; count], 100))
                .iter()
                .map(|(x, _)| *x)
                .collect();

            assert_eq!(xs.len(), count, "every sample is a vertex");
            assert_eq!(xs.first(), Some(&0.0), "{count} samples should start at the left");
            assert!(
                (xs.last().unwrap() - SPARK_WIDTH).abs() < 0.01,
                "{count} samples should reach the right edge, got {:?}",
                xs.last()
            );
            // Evenly spread, and in order.
            assert!(
                xs.windows(2).all(|w| w[1] > w[0]),
                "samples should march left to right"
            );
        }
    }

    /// Zero sits on the baseline and the peak reaches the top - the viewbox is
    /// inverted, because SVG y grows downward and throughput does not.
    #[test]
    fn the_scale_runs_from_the_baseline_to_the_peak() {
        let ys: Vec<i64> = points(&spark_path(&[0, 50, 100], 100))
            .iter()
            .map(|(_, y)| *y)
            .collect();
        assert_eq!(ys, vec![SPARK_HEIGHT, SPARK_HEIGHT / 2, 0]);
    }

    /// The scale is whatever peak it is handed, not the series' own maximum.
    ///
    /// Both charts rely on this in opposite directions: each passes its own
    /// peak so it fills its own height, and the same values passed a larger
    /// peak must draw shorter. Computing the maximum inside would make the
    /// second of those impossible and quietly ignore the argument.
    #[test]
    fn the_series_is_drawn_against_the_peak_it_is_given() {
        let values = [0, 10];

        // Its own peak: the busiest sample reaches the top.
        let own = points(&spark_path(&values, 10)).last().unwrap().1;
        assert_eq!(own, 0, "against its own peak the series fills the height");

        // A peak a hundred times larger: the same values barely leave the
        // baseline. This is what a shared scale would have done to upload.
        let shared = points(&spark_path(&values, 1000)).last().unwrap().1;
        assert!(
            shared > SPARK_HEIGHT - 10,
            "against a far larger peak it should stay low, got y={shared}"
        );
    }

    /// An idle session is all zeroes, and dividing by that peak must not
    /// panic - which is the state the chart spends most of its life in.
    #[test]
    fn an_idle_session_draws_a_flat_line_rather_than_dividing_by_zero() {
        let ys: Vec<i64> = points(&spark_path(&[0, 0, 0, 0], 0))
            .iter()
            .map(|(_, y)| *y)
            .collect();
        assert_eq!(ys, vec![SPARK_HEIGHT; 4]);
    }

    /// Rates are i64 and come from outside; a negative one must not be drawn
    /// above the top of the box.
    #[test]
    fn values_outside_the_scale_are_clamped_into_the_box() {
        for (values, peak) in [(vec![0_i64, -5], 100_i64), (vec![0, 500], 100)] {
            for (_, y) in points(&spark_path(&values, peak)) {
                assert!(
                    (0..=SPARK_HEIGHT).contains(&y),
                    "y={y} escaped the viewbox for {values:?}"
                );
            }
        }
    }
}

/// Ask before migrating from `source`, then run it with a progress window.
///
/// A dialog rather than a toast-and-go: this can add hundreds of torrents, and
/// with purging ticked it removes everything already here first. Both choices
/// are made in one place, and the answer afterwards says what actually landed
/// rather than only what succeeded.
fn open_migrate(window: &MainWindow, ui: &Rc<Ui>, source: crate::core::migrate::Source) {
    // Where the client usually keeps its profile - or, when it is not
    // installed here, wherever the person says it is. A backup copied off
    // another machine is the case this exists for, and it is also the way
    // round that cannot be wrong: nothing is assumed about a folder that was
    // chosen deliberately.
    let path = match source.detect() {
        Some(found) => found,
        None => {
            let title = {
                let tr = ui.tr.borrow();
                tr.i18n1("migrate_pick_folder", source.label())
            };
            // Cancelling the picker is an answer, not an error.
            let Some(picked) = ask(rfd::FileDialog::new().set_title(title), |p| p.pick_folder()) else {
                return;
            };
            // Checked here rather than after the confirmation dialog: being
            // told the folder is wrong is only useful before deciding what to
            // do with it.
            match source.resolve(&picked) {
                Some(root) => root,
                None => {
                    let tr = ui.tr.borrow();
                    toast(window, &tr.i18n1("migrate_not_found", source.label()), true);
                    return;
                }
            }
        }
    };
    ask_migrate(window, ui, source, path);
}

/// Ask before importing from the profile found at `path`; Ok starts it.
fn ask_migrate(window: &MainWindow, ui: &Rc<Ui>, source: crate::core::migrate::Source, path: std::path::PathBuf) {
    let Ok(dialog) = PicoImportDialog::new()
        .inspect_err(|err| tracing::error!("cannot create the migration dialog: {err}"))
    else {
        return;
    };

    {
        let tr = ui.tr.borrow();
        // Slint's `L.s` passes no arguments, so a title with a {0} in it would
        // show the placeholder. Built here, where the name is known.
        dialog.set_window_title(tr.i18n1("import_from_app", source.label()).into());
        dialog.set_ask_text(tr.i18n1("pico_import_ask", source.label()).into());
        dialog.set_settings_text(tr.i18n1("pico_import_settings", source.label()).into());
        dialog.set_can_settings(source.carries_settings());
        // Cancel rolls back everything except this. Said where the tick box
        // is, not in the progress window, because by then it is too late.
        dialog.set_purge_warning(tr.i18n("migrate_purge_warning").into());
    }

    {
        let (weak, u, owner) = (dialog.as_weak(), ui.clone(), window.as_weak());
        dialog.on_confirmed(move |purge, settings, paused| {
            if let Some(d) = weak.upgrade() {
                dismiss(&u, &d);
            }
            let Some(window) = owner.upgrade() else { return };
            let options = crate::bittorrent::session::ImportOptions { purge, settings, paused };
            run_migration(&window, &u, source, path.clone(), options);
        });
    }
    dialog.on_cancelled(closer(&dialog, ui));

    // Globals are per top-level component: an unwired L returns "" for every
    // caption, which is a dialog with blank buttons.
    present(ui, &ui.pico_dialog, dialog);
}

/// The progress window for a migration from `source`, on screen. Its Cancel
/// raises `cancel`; the worker reads it between torrents.
fn migrate_progress(
    ui: &Rc<Ui>,
    source: crate::core::migrate::Source,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Option<slint::Weak<MigrateProgressDialog>> {
    use std::sync::atomic::Ordering;

    let progress = MigrateProgressDialog::new()
        .inspect_err(|err| tracing::error!("cannot create the progress window: {err}"))
        .ok()?;
    {
        let tr = ui.tr.borrow();
        progress.set_heading(tr.i18n1("migrate_heading", source.label()).into());
        progress.set_indeterminate(true);
        progress.set_current(tr.i18n1("migrate_scanning", source.label()).into());
    }

    // Cancel sets the flag and greys itself; the worker notices between
    // torrents and rolls back. Nothing is killed mid-add.
    {
        let (weak, c) = (progress.as_weak(), cancel.clone());
        progress.on_cancel(move || {
            c.store(true, Ordering::Relaxed);
            if let Some(d) = weak.upgrade() {
                d.set_cancelling(true);
            }
        });
    }
    progress.on_closed(closer(&progress, ui));

    let handle = progress.as_weak();
    present(ui, &ui.migrate_dialog, progress);
    Some(handle)
}

/// Run the migration on a worker thread, reporting into a progress window.
///
/// Off the UI thread because it adds torrents one at a time and rechecks each
/// against the disk: on the event loop the window would stop painting and look
/// like a crash, which is exactly what the progress window exists to prevent.
fn run_migration(
    window: &MainWindow,
    ui: &Rc<Ui>,
    source: crate::core::migrate::Source,
    path: std::path::PathBuf,
    options: crate::bittorrent::session::ImportOptions,
) {
    use crate::core::migrate::Phase;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let cancel = Arc::new(AtomicBool::new(false));
    let Some(handle) = migrate_progress(ui, source, cancel.clone()) else { return };

    let session = ui.session.clone();
    // Raised for the worker's lifetime, so the per-add toasts stay quiet
    // while it runs. Lowered in the completion handler below, whatever the
    // outcome - an early return would leave every later add silent.
    let migrating = ui.migrating.clone();
    let migrate_done = ui.migrate_done.clone();
    migrating.store(true, Ordering::Relaxed);
    migrate_done.store(false, Ordering::Relaxed);
    ui.migrate_quiet.set(0);
    // For the one toast that IS wanted: the total, once, at the end.
    let owner = window.as_weak();
    // The report is written on the worker, which cannot reach the translator
    // behind the UI's `RefCell` - so it takes its own copy.
    let tr = ui.tr.borrow().clone();

    std::thread::spawn(move || {

        let on_progress = |p: crate::core::migrate::Progress| {
            let h = handle.clone();
            // The phase names itself. `p.current` is an info hash, which is
            // not something to put in front of anyone - the counts carry the
            // detail instead.
            let label = match p.phase {
                Phase::Scanning => tr.i18n1("migrate_scanning", source.label()),
                Phase::Purging => tr.i18n("migrate_purging"),
                Phase::Adding => tr.i18n("migrate_adding"),
                Phase::Reverting => tr.i18n("migrate_undoing"),
                Phase::Done => String::new(),
            };
            let counts = if p.total > 0 {
                format!("{} / {}", p.done, p.total)
            } else {
                String::new()
            };
            let fraction = if p.total > 0 {
                p.done as f32 / p.total as f32
            } else {
                0.0
            };
            // Scanning is the only phase with no total to divide by. Purging
            // and reverting both know theirs, so they get a real bar.
            let indeterminate = matches!(p.phase, Phase::Scanning);
            let _ = h.upgrade_in_event_loop(move |d| {
                d.set_current(label.into());
                d.set_counts(counts.into());
                d.set_fraction(fraction);
                d.set_indeterminate(indeterminate);
            });
        };

        let result = session.migrate_from(source, &path, options, &cancel, on_progress);
        let summary = match &result {
            Err(err) => err.to_string(),
            Ok(report) => {
                if report.cancelled {
                    tr.i18n1("migrate_reverted", &report.reverted.to_string())
                } else {
                    let mut text = tr.i18n_args(
                        "pico_import_done",
                        &[&report.imported.to_string(), &report.skipped.to_string()],
                    );
                    if report.failed > 0 {
                        text.push(' ');
                        text.push_str(&tr.i18n1("pico_import_failed", &report.failed.to_string()));
                    }
                    if report.settings > 0 {
                        text.push(' ');
                        text.push_str(&tr.i18n1("pico_import_copied", &report.settings.to_string()));
                    }
                    text
                }
            }
        };

        // The worker is done; the engine's events are not. The drain clears
        // `migrating` once it sees a quiet tick.
        migrate_done.store(true, Ordering::Relaxed);
        let shown = summary.clone();
        let _ = handle.upgrade_in_event_loop(move |d| {
            d.set_finished(true);
            d.set_summary(summary.into());
        });
        // The progress window says it too, but that window is one someone
        // closes and forgets; the toast is what is still there afterwards.
        let _ = owner.upgrade_in_event_loop(move |w| {
            toast(&w, &shown, false);
        });
    });
}
