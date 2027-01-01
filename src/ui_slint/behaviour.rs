//! The desktop window, used: every control driven through the callback it
//! raises, and what it did read back from the session, the settings, the disk
//! and the models the window draws from.
//!
//! The screenshot test shows each window; this one checks they work. It runs
//! the real program on the same in-memory platform (see `shots.rs`) against a
//! session that talks to nobody, so nothing reaches the screen, the network or
//! the developer's own NanoTorrent. Native file dialogs never open under test:
//! their answers come from [`super::PICKS`].

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, Model, SharedString};

use super::shots::{pump, run_scripted, target};
use super::{Cols, MainWindow, Row, Ui};
use crate::bittorrent::session::live_tests::{Live, folder, make};
use crate::bittorrent::session::{self, AddTorrentSource};
use crate::bittorrent::torrent_create::TorrentVersion;
use crate::bittorrent::torrentstatus::State;

/// How long anything may take: a debug build hashing on a loaded machine.
const PATIENCE: Duration = Duration::from_secs(30);

/// Two magnets no swarm will ever answer for.
const MAGNET_A: &str = "magnet:?xt=urn:btih:1111111111111111111111111111111111111111&dn=Magnet%20A";
const MAGNET_B: &str = "magnet:?xt=urn:btih:2222222222222222222222222222222222222222&dn=Magnet%20B";
const SEARCH_HIT: &str = "3333333333333333333333333333333333333333";

struct App {
    w: MainWindow,
    ui: Rc<Ui>,
    model: Rc<slint::VecModel<Row>>,
    root: PathBuf,
}

impl App {
    /// The refresh tick, now rather than within the next second.
    fn tick(&self) {
        super::refresh(&self.w, &self.ui, &self.model);
    }

    /// The torrent names the list shows, top to bottom.
    fn shown(&self) -> Vec<String> {
        self.w.get_rows().iter().map(|r| r.name.to_string()).collect()
    }

    /// The list's row for `name`, as drawn.
    fn row(&self, name: &str) -> Row {
        self.w.get_rows().iter().find(|r| r.name == name).unwrap_or_else(|| panic!("no row {name}"))
    }

    fn hash(&self, name: &str) -> String {
        self.ui
            .session
            .torrents(&self.ui.labels())
            .into_iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("{name} is not in the session"))
            .info_hash
    }

    fn index(&self, name: &str) -> i32 {
        self.tick();
        self.ui.rows.borrow().iter().position(|r| r.name == name).unwrap_or_else(|| panic!("{name} is not listed")) as i32
    }

    /// A plain click on the row for `name`.
    fn select(&self, name: &str) -> String {
        self.w.invoke_row_pressed(self.index(name), false, false);
        self.hash(name)
    }

    fn selected(&self) -> Vec<String> {
        let mut names: Vec<String> = self.w.get_rows().iter().filter(|r| r.selected).map(|r| r.name.to_string()).collect();
        names.sort();
        names
    }

    fn tr(&self, key: &str) -> String {
        self.ui.tr.borrow().i18n(key)
    }

    fn toast(&self) -> String {
        self.w.get_toast().to_string()
    }

    fn key(&self, text: SharedString) {
        self.w.window().dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        self.w.window().dispatch_event(WindowEvent::KeyReleased { text });
        pump(30);
    }
}

/// Pump the event loop until `done` holds, or fail naming `what`.
fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        pump(25);
    }
}

/// The dialog in `slot`, which must be open.
fn dialog<T: ComponentHandle>(slot: &std::cell::RefCell<Option<T>>, what: &str) -> T {
    let dialog = slot.borrow().as_ref().map(T::clone_strong);
    let dialog = dialog.unwrap_or_else(|| panic!("{what} did not open"));
    assert!(dialog.window().is_visible(), "{what} is not on screen");
    dialog
}

fn closed<T: ComponentHandle>(slot: &std::cell::RefCell<Option<T>>) -> bool {
    slot.borrow().as_ref().is_none_or(|d| !d.window().is_visible())
}

fn picks(paths: &[&Path]) {
    *super::PICKS.lock().unwrap() = paths.iter().map(|p| p.to_path_buf()).collect();
}

fn opened(target: &str) -> bool {
    crate::core::utils::OPENED.lock().unwrap().iter().any(|t| t.contains(target))
}

// --- the script --------------------------------------------------------------

fn script(root: PathBuf) {
    let (w, ui, model) = target();
    let app = App { w, ui, model, root };
    until("the list to fill", || {
        app.tick();
        app.shown().len() == 3
    });

    selection(&app);
    details(&app);
    actions(&app);
    sorting_and_console(&app);
    columns_and_view(&app);
    labels_tags_and_filters(&app);
    adding(&app);
    creating(&app);
    completion(&app);
    rename_move_and_remove(&app);
    preferences(&app);
    plugins_and_search(&app);
    prompts(&app);
}

/// Click, ctrl-click, shift-click, Ctrl+A, the arrow keys and clearing, and
/// the details panel following the first selected row.
fn selection(app: &App) {
    let names = app.shown();
    app.w.invoke_row_pressed(0, false, false);
    assert_eq!(app.selected(), vec![names[0].clone()]);
    assert_eq!(app.w.get_selected_count(), 1);
    assert_eq!(app.w.get_d_name(), names[0].as_str(), "the details panel did not follow the click");

    // Ctrl adds and takes away; the anchor moves with it.
    app.w.invoke_row_pressed(2, true, false);
    assert_eq!(app.selected().len(), 2);
    app.w.invoke_row_pressed(0, true, false);
    assert_eq!(app.selected(), vec![names[2].clone()]);
    // Shift takes everything from the anchor - the last click, ctrl or not,
    // which was row 0 - to the row clicked.
    app.w.invoke_row_pressed(2, false, true);
    assert_eq!(app.selected().len(), 3);

    app.w.invoke_clear_selection();
    assert!(app.selected().is_empty());
    assert_eq!(app.w.get_d_name(), "-", "clearing the selection left the details up");

    // The same from the keyboard, which the list's FocusScope handles.
    app.w.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Control.into() });
    app.key("a".into());
    app.w.window().dispatch_event(WindowEvent::KeyReleased { text: Key::Control.into() });
    assert_eq!(app.selected().len(), 3, "Ctrl+A did not select every row");
    app.key(Key::Home.into());
    assert_eq!(app.selected(), vec![names[0].clone()], "Home did not go to the first row");
    app.key(Key::DownArrow.into());
    assert_eq!(app.selected(), vec![names[1].clone()], "Down did not walk to the next row");
    app.key(Key::End.into());
    assert_eq!(app.selected(), vec![names[2].clone()], "End did not go to the last row");
}

/// The Files and Trackers tabs, and what their controls change in the session.
fn details(app: &App) {
    let hash = app.select("Holiday Photos");
    app.w.set_current_tab(1);
    app.w.invoke_tab_changed();
    let files = || app.w.get_detail_files().iter().collect::<Vec<_>>();
    let file = |name: &str| files().into_iter().find(|f| f.name == name).unwrap_or_else(|| panic!("no file row {name}"));
    until("the Files tab to fill", || files().len() == 4);
    let sub = files().into_iter().find(|f| f.index < 0).expect("no folder row");
    assert_eq!(sub.name, "sub");

    // A priority picked from the file's menu is stored and drawn at once.
    let b = file("b.bin").index;
    app.w.invoke_set_file_priority(b, session::PRIORITY_HIGH as i32);
    assert_eq!(app.ui.session.file_priorities(&hash).get(&(b as usize)), Some(&session::PRIORITY_HIGH));
    assert_eq!(file("b.bin").priority_name, app.tr("priority_high").as_str());
    // Skip is the include tick seen from the other side.
    let c = file("c.bin").index;
    app.w.invoke_set_file_priority(c, session::PRIORITY_SKIP as i32);
    until("c.bin to be left out", || !app.ui.session.files(&hash).iter().any(|f| f.index == c as usize && f.included));
    assert!(!file("c.bin").included);
    app.w.invoke_set_file_priority(c, session::PRIORITY_NORMAL as i32);
    until("c.bin to be back in", || app.ui.session.files(&hash).iter().any(|f| f.index == c as usize && f.included));

    // A folder shuts and opens on a click, and stays as it was left.
    app.w.invoke_toggle_detail_folder(sub.path.clone());
    assert_eq!(files().len(), 2, "the shut folder still shows its files");
    app.w.invoke_toggle_detail_folder(sub.path.clone());
    assert_eq!(files().len(), 4);

    // A double-click opens the file itself.
    let row = files().iter().position(|f| f.name == "a.bin").unwrap() as i32;
    app.w.invoke_file_open(row);
    assert!(opened("a.bin"), "opening a file did not ask the desktop to open it");

    // Trackers: added in a new tier, edited after a confirmation, removed. Each
    // makes the session forget and re-add the torrent in the background.
    app.w.set_current_tab(3);
    app.w.invoke_tab_changed();
    let tiers = || app.ui.session.tracker_tiers(&hash).concat();
    let first = "udp://127.0.0.1:9/announce";
    let second = "udp://127.0.0.1:9/edited";

    app.w.set_new_tracker("not a tracker".into());
    app.w.invoke_add_tracker();
    assert!(app.w.get_toast_error(), "a bad tracker address was not refused");
    assert!(tiers().is_empty());

    // The list is stored at once; the engine has it once the torrent is back
    // under a new id. The next change waits for that, as a person would.
    let readded = |before: Option<usize>| app.ui.session.engine_id(&hash).is_some_and(|id| Some(id) != before);
    let engine = app.ui.session.engine_id(&hash);
    app.w.set_new_tracker(first.into());
    app.w.invoke_add_tracker();
    assert_eq!(app.toast(), app.tr("add_tracker"));
    assert_eq!(app.w.get_new_tracker(), "", "the field was not emptied after an add");
    until("the tracker to be added", || tiers() == [first] && readded(engine));
    until("the tracker to be listed", || {
        app.w.invoke_tab_changed();
        app.w.get_detail_trackers().iter().any(|t| t.url == first)
    });

    app.ui.cfg.set(super::CONFIRM_TRACKER_KEY, &true);
    app.w.set_tracker_target(first.into());
    app.w.set_tracker_selected(0);
    app.w.invoke_edit_tracker();
    assert_eq!(app.w.get_tracker_editing_row(), 0, "the row did not turn into a field");
    assert_eq!(app.w.get_tracker_edit_text(), first);
    app.w.set_tracker_edit_text(second.into());
    let engine = app.ui.session.engine_id(&hash);
    app.w.invoke_commit_tracker_edit();
    assert_eq!(app.w.get_tracker_editing_row(), -1);
    let confirm = dialog(&app.ui.remove_dialog, "the tracker edit question");
    assert_eq!(confirm.get_subject(), second);
    // "Don't ask again", and yes.
    confirm.invoke_chosen(false, true);
    assert!(!app.ui.cfg.get_bool(super::CONFIRM_TRACKER_KEY), "don't-ask-again was not kept");
    until("the edit to land", || tiers() == [second] && readded(engine));

    // Not asked any more: removed straight away.
    let engine = app.ui.session.engine_id(&hash);
    app.w.set_tracker_target(second.into());
    app.w.invoke_remove_tracker();
    until("the tracker to be removed", || tiers().is_empty() && readded(engine));
    until("the torrent to be back after the re-add", || app.ui.session.torrent(&hash).is_some_and(|t| t.progress >= 1.0));
    app.w.set_current_tab(0);
}

/// The menu and context-menu commands, by what they do to the torrents.
fn actions(app: &App) {
    // Pause and resume, and the context menu greying out the one that does
    // not apply.
    let iso = app.select("distro.iso");
    app.w.invoke_context_menu(app.index("distro.iso"));
    assert!(app.w.get_ctx_can_pause() && !app.w.get_ctx_can_resume());
    app.w.invoke_action("pause".into());
    until("the pause", || app.ui.session.torrent(&iso).is_some_and(|t| t.paused));
    app.tick();
    assert_eq!(app.row("distro.iso").dl, "-", "a paused torrent still shows a rate");
    app.w.invoke_context_menu(app.index("distro.iso"));
    assert!(!app.w.get_ctx_can_pause() && app.w.get_ctx_can_resume());
    app.w.invoke_action("resume".into());
    until("the resume", || app.ui.session.torrent(&iso).is_some_and(|t| !t.paused));

    // Per-torrent share limits from the context menu: global, none, a preset.
    app.w.invoke_set_torrent_ratio(2);
    assert_eq!(app.ui.session.share_overrides(&iso).0, Some(1.0));
    app.w.invoke_set_torrent_ratio(1);
    assert_eq!(app.ui.session.share_overrides(&iso).0, Some(0.0));
    app.w.invoke_set_torrent_ratio(0);
    assert_eq!(app.ui.session.share_overrides(&iso).0, None);
    app.w.invoke_set_torrent_seed_time(3);
    assert_eq!(app.ui.session.share_overrides(&iso).1, Some(60));
    app.w.invoke_set_torrent_seed_time(0);
    assert_eq!(app.ui.session.share_overrides(&iso).1, None);

    // Copying, onto the test clipboard, and saying so.
    app.w.invoke_action("copy-hash".into());
    assert_eq!(*super::CLIPBOARD.lock().unwrap(), iso);
    assert_eq!(app.toast(), app.tr("copied_to_clipboard"));
    app.w.invoke_action("copy-magnet".into());
    assert!(super::CLIPBOARD.lock().unwrap().starts_with(&format!("magnet:?xt=urn:btih:{iso}")));

    // What is handed to the desktop to open.
    app.w.invoke_action("open-folder".into());
    assert!(opened(&app.root.join("data").to_string_lossy()), "Open folder did not open the save folder");
    app.w.invoke_action("docs".into());
    assert!(opened(super::WEBSITE));
    app.w.invoke_action("plugin-docs".into());
    assert!(opened(super::PLUGIN_DOCS));

    // The turtle: the manual switch, read back by the toolbar on the tick.
    app.w.invoke_action("alt-speed".into());
    assert!(app.ui.cfg.get_bool("speed.alt_enabled"));
    app.tick();
    assert!(app.w.get_alt_speed_on());
    app.w.invoke_action("alt-speed".into());
    app.tick();
    assert!(!app.w.get_alt_speed_on());

    // Queue moves, on the stopped one at the bottom.
    let movie = app.select("Open Movie");
    let position = || app.ui.session.torrent(&movie).unwrap().queue_position;
    assert_eq!(position(), 2);
    for (what, want) in [("queue-top", 0), ("queue-down", 1), ("queue-bottom", 2), ("queue-up", 1), ("queue-bottom", 2)] {
        app.w.invoke_action(what.into());
        until(what, || position() == want);
    }
    app.tick();
    assert_eq!(app.shown().last().map(String::as_str), Some("Open Movie"), "the list is not in queue order");
}

/// Column headers sort by the value, not the text; the console narrows.
fn sorting_and_console(app: &App) {
    app.w.invoke_sort(0);
    app.tick();
    assert_eq!(app.shown(), ["distro.iso", "Holiday Photos", "Open Movie"]);
    assert!(app.w.get_sort_ascending() && app.w.get_sort_column() == 0);
    app.w.invoke_sort(0);
    app.tick();
    assert_eq!(app.shown(), ["Open Movie", "Holiday Photos", "distro.iso"], "a second click did not flip the sort");
    // Size: by bytes, the name breaking the tie between the two folders.
    app.w.invoke_sort(2);
    app.tick();
    assert_eq!(app.shown(), ["Holiday Photos", "Open Movie", "distro.iso"]);
    app.w.invoke_sort(1);

    app.w.invoke_console_changed("name contains \"iso\"".into());
    assert_eq!(app.shown(), ["distro.iso"]);
    assert!(app.w.get_console_valid());
    // Half-typed: marked, and the last good filter stays in force.
    app.w.invoke_console_changed("name contains".into());
    assert!(!app.w.get_console_valid());
    assert_eq!(app.shown(), ["distro.iso"]);
    app.w.invoke_console_changed("".into());
    assert_eq!(app.shown().len(), 3);
}

/// Column order, widths and the View toggles are remembered.
fn columns_and_view(app: &App) {
    let order = || app.w.global::<Cols>().get_order().iter().collect::<Vec<i32>>();
    let saved = || app.ui.cfg.get_persistent(super::COLUMN_ORDER_KEY).unwrap_or_default();
    app.w.invoke_column_move_to(4, 0);
    assert_eq!(order()[0], 4);
    assert!(saved().starts_with("4,0,"), "{}", saved());
    // Dropped past the end: Name goes last.
    app.w.invoke_column_dropped(0, 100_000.0);
    assert_eq!(order().last(), Some(&0));
    app.w.invoke_column_move_to(-1, 0);
    assert_eq!(order()[..3], [0, 1, 2], "reset did not restore the default order");

    let widths = || app.ui.cfg.get_column_widths("torrents");
    app.w.invoke_column_resized(0, 2, 150.0);
    assert_eq!(widths().get(&2), Some(&150.0));
    app.w.invoke_columns_reset(0);
    assert_eq!(widths().len(), app.w.global::<Cols>().get_w().row_count(), "reset did not store every width");
    app.w.invoke_column_resized(0, 0, 5.0);
    app.w.invoke_column_fit(0, 0);
    assert!(widths()[&0] > 5.0, "fitting the Name column left it at 5px");

    app.w.invoke_view_toggled("ui.show_status_bar".into(), false);
    assert!(!app.ui.cfg.get_bool("ui.show_status_bar"));
    app.w.invoke_view_toggled("ui.show_status_bar".into(), true);
    app.w.invoke_panel_resized(300.0, 500.0);
    assert_eq!(app.ui.cfg.get_persistent("ui.details_height").as_deref(), Some("300"));
    app.w.invoke_chart_width_done("ui.chart_down_width".into(), 120.0);
    assert_eq!(app.ui.cfg.get_persistent("ui.chart_down_width").as_deref(), Some("120"));
    app.w.invoke_pick_theme("dark".into());
    assert_eq!(app.ui.cfg.get_string("theme_id").as_deref(), Some("dark"));
    assert_eq!(app.w.get_theme_id(), "dark");
    app.w.invoke_pick_theme("light".into());
}

/// Labels and filters made in Preferences, assigned and filtered by from the
/// main window; tags made there, toggled from the context menu.
fn labels_tags_and_filters(app: &App) {
    app.w.invoke_action("preferences".into());
    let prefs = dialog(&app.ui.prefs_dialog, "Preferences");
    let names = |m: slint::ModelRc<SharedString>| m.iter().map(|s| s.to_string()).collect::<Vec<_>>();

    // A label, written through at once - Cancel does not take it back.
    prefs.set_edit_label_name("ISOs".into());
    prefs.set_edit_label_path(app.root.join("isos").to_string_lossy().as_ref().into());
    prefs.invoke_save_label();
    assert!(names(prefs.get_labels()).contains(&String::from("ISOs")));
    assert_eq!(prefs.get_edit_label_name(), "", "the editor was not cleared");
    let label = app.ui.cfg.get_labels().into_iter().find(|l| l.name == "ISOs").expect("the label was not stored");
    assert!(label.save_path_enabled);

    // A filter that does not parse is refused; one that does is kept.
    prefs.set_edit_filter_name("Big".into());
    prefs.set_edit_filter_rule("size >".into());
    prefs.invoke_filter_rule_changed("size >".into());
    assert!(!prefs.get_filter_valid());
    prefs.invoke_save_filter();
    assert!(!app.ui.cfg.get_filters().iter().any(|f| f.name == "Big"), "a broken filter was stored");
    prefs.set_edit_filter_rule("size > 200000".into());
    prefs.invoke_filter_rule_changed("size > 200000".into());
    assert!(prefs.get_filter_valid());
    prefs.invoke_save_filter();
    assert!(app.ui.cfg.get_filters().iter().any(|f| f.name == "Big"));

    // A tag, once however often it is typed.
    for _ in 0..2 {
        prefs.set_new_tag(" linux ".into());
        prefs.invoke_add_tag();
    }
    assert_eq!(names(prefs.get_tag_names()), ["linux"]);
    assert_eq!(prefs.get_new_tag(), "");
    prefs.invoke_cancelled();
    until("Preferences to close", || closed(&app.ui.prefs_dialog));

    // The context menu offers them, with "None" first.
    let iso = app.select("distro.iso");
    app.w.invoke_context_menu(app.index("distro.iso"));
    let labels = names(app.w.get_ctx_label_names());
    assert_eq!(labels[0], app.tr("none"));
    let at = labels.iter().position(|l| l == "ISOs").unwrap() as i32;
    app.w.invoke_assign_label(at);
    assert_eq!(app.row("distro.iso").label, "ISOs", "the row did not show its new label");
    assert_eq!(app.ui.session.torrent(&iso).unwrap().label_id, Some(label.id));

    app.w.invoke_pick_label(at);
    assert_eq!(app.shown(), ["distro.iso"], "the label menu did not narrow the list");
    app.w.invoke_pick_label(0);
    assert_eq!(app.shown().len(), 3);
    let big = 1 + app.ui.cfg.get_filters().iter().position(|f| f.name == "Big").unwrap() as i32;
    app.w.invoke_pick_filter(big);
    assert_eq!(app.shown(), ["distro.iso"], "the filter menu did not narrow the list");
    app.w.invoke_pick_filter(0);
    assert_eq!(app.shown().len(), 3);

    // A tag toggles on every selected torrent, and the tick follows.
    let tags = names(app.w.get_ctx_tag_names());
    let linux = tags.iter().position(|t| t == "linux").unwrap();
    assert_eq!(app.w.get_ctx_tag_on().row_data(linux), Some(false));
    app.w.invoke_toggle_tag(linux as i32);
    assert!(app.ui.cfg.tags_for(&iso).iter().any(|t| t.name == "linux"));
    assert_eq!(app.w.get_ctx_tag_on().row_data(linux), Some(true));
    app.w.invoke_toggle_tag(linux as i32);
    assert!(app.ui.cfg.tags_for(&iso).is_empty());
    app.w.invoke_toggle_tag(linux as i32);

    // Back in Preferences: rename the label, delete it, the filter and the
    // tag - each taken off the torrents that carried it.
    app.w.invoke_action("preferences".into());
    let prefs = dialog(&app.ui.prefs_dialog, "Preferences");
    let at = names(prefs.get_labels()).iter().position(|l| l == "ISOs").unwrap() as i32;
    prefs.invoke_pick_label(at);
    assert_eq!(prefs.get_edit_label_name(), "ISOs");
    prefs.set_edit_label_name("Images".into());
    prefs.invoke_save_label();
    let renamed = app.ui.cfg.get_labels().into_iter().find(|l| l.name == "Images").expect("the rename was not stored");
    assert_eq!(renamed.id, label.id, "editing a label made a new one");
    app.tick();
    assert_eq!(app.row("distro.iso").label, "Images");
    prefs.invoke_pick_label(at);
    prefs.invoke_delete_label();
    assert!(!app.ui.cfg.get_labels().iter().any(|l| l.id == label.id));
    app.tick();
    assert_eq!(app.row("distro.iso").label, "", "a deleted label stayed on its torrent");

    let at = names(prefs.get_filters()).iter().position(|f| f == "Big").unwrap() as i32;
    prefs.invoke_pick_filter(at);
    assert_eq!(prefs.get_edit_filter_rule(), "size > 200000");
    prefs.invoke_delete_filter();
    assert!(!app.ui.cfg.get_filters().iter().any(|f| f.name == "Big"));

    prefs.set_tag_index(0);
    prefs.invoke_delete_tag();
    assert!(app.ui.cfg.get_tags().is_empty());
    assert!(app.ui.cfg.tags_for(&iso).is_empty(), "a deleted tag stayed on its torrent");
    prefs.invoke_cancelled();
    until("Preferences to close", || closed(&app.ui.prefs_dialog));
}

/// The Add dialog, from every way in: what is chosen in it is what the
/// session gets.
fn adding(app: &App) {
    let source = folder(&app.root.join("source").join("Season 1"));
    let bytes = make(&source, TorrentVersion::V1);
    let parsed = crate::ui::torrentfile::parse(&bytes).unwrap();
    let index = |name: &str| parsed.files.iter().find(|f| f.path.ends_with(name)).unwrap().index as i32;
    let into = app.root.join("added");
    std::fs::create_dir_all(&into).unwrap();

    // A .torrent and a magnet in one batch.
    app.ui.pending.borrow_mut().push(AddTorrentSource::TorrentFileBytes(bytes.clone()));
    app.ui.pending.borrow_mut().push(AddTorrentSource::MagnetUri(MAGNET_A.into()));
    super::show_next_pending(&app.ui);
    let add = dialog(&app.ui.torrent_dialog, "the Add dialog");
    assert_eq!(add.get_queue().row_count(), 2);
    assert_eq!(add.get_torrent_name(), "Season 1");
    let files = || add.get_files().iter().collect::<Vec<_>>();
    let file = |name: &str| files().into_iter().find(|f| f.name == name).unwrap();
    assert_eq!(files().len(), 4, "a folder and three files");
    let sub = file("sub").path;

    // Unticking a file leaves its folder half-ticked; a folder untick and
    // re-tick takes all of it; folding hides and keeps the choices.
    add.invoke_toggle_file(index("c.bin"));
    assert!(!file("c.bin").included);
    assert!(file("sub").partial);
    add.invoke_include_files(sub.clone(), false);
    assert!(!file("b.bin").included && !file("sub").included);
    add.invoke_include_files(sub.clone(), true);
    assert!(file("b.bin").included && file("c.bin").included);
    add.invoke_toggle_file(index("c.bin"));
    add.invoke_toggle_folder(sub.clone());
    assert_eq!(files().len(), 2);
    add.invoke_toggle_folder(sub);
    add.invoke_set_priority(index("a.bin"), SharedString::new(), session::PRIORITY_MAX as i32);
    assert_eq!(file("a.bin").priority, session::PRIORITY_MAX as i32);

    // The magnet's row has no files yet and says why; going back keeps the
    // first torrent's choices.
    add.invoke_select_torrent(1);
    assert_eq!(add.get_files().row_count(), 0);
    assert!(!add.get_files_note().is_empty());
    add.invoke_select_torrent(0);
    assert!(!file("c.bin").included, "switching torrents lost the untick");

    add.set_save_path(into.to_string_lossy().as_ref().into());
    add.invoke_save_path_changed(add.get_save_path());
    assert!(!add.get_free_space().is_empty(), "no free space shown for an existing folder");
    add.set_start_torrent(false);
    add.set_top_of_queue(true);
    add.invoke_accepted();
    assert!(app.ui.torrent_dialog.borrow().is_none(), "Add did not close the dialog");

    until("the batch to be added", || {
        app.ui.session.torrents(&Default::default()).iter().any(|t| t.name == "Season 1")
            && app.ui.session.exists("1111111111111111111111111111111111111111")
    });
    let season = app.hash("Season 1");
    // Checked before it is anything else: settled is past that.
    until("Season 1 to settle", || app.ui.session.torrent(&season).is_some_and(|t| t.state != State::CheckingFiles));
    let t = app.ui.session.torrent(&season).unwrap();
    assert!(Path::new(&t.save_path).starts_with(&into), "not saved where the dialog said: {}", t.save_path);
    assert!(t.paused, "added started, with Start unticked: {:?}", (t.state, t.progress, &t.error));
    assert_eq!(t.queue_position, 0, "not put at the top of the queue");
    let files = app.ui.session.files(&season);
    let included = |name: &str| files.iter().find(|f| f.name.ends_with(name)).unwrap().included;
    assert!(included("a.bin") && included("b.bin") && !included("c.bin"));
    let levels = app.ui.session.file_priorities(&season);
    assert_eq!(levels.get(&(index("a.bin") as usize)), Some(&session::PRIORITY_MAX));
    assert_eq!(levels.get(&(index("c.bin") as usize)), Some(&session::PRIORITY_SKIP));

    // The same torrent again: the toast says it is already there.
    app.ui.pending.borrow_mut().push(AddTorrentSource::TorrentFileBytes(bytes.clone()));
    super::show_next_pending(&app.ui);
    dialog(&app.ui.torrent_dialog, "the Add dialog").invoke_accepted();
    let duplicate = app.ui.tr.borrow().i18n1("torrents_duplicate", "1");
    let end = Instant::now() + Duration::from_secs(5);
    while !app.toast().contains(&duplicate) {
        assert!(Instant::now() < end, "no duplicate toast; it says {:?}", app.toast());
        app.tick();
        pump(25);
    }

    // Cancel adds nothing.
    let count = || app.ui.session.torrents(&Default::default()).len();
    let before = count();
    let other = folder(&app.root.join("source").join("Not Added"));
    app.ui.pending.borrow_mut().push(AddTorrentSource::TorrentFileBytes(make(&other, TorrentVersion::V1)));
    super::show_next_pending(&app.ui);
    dialog(&app.ui.torrent_dialog, "the Add dialog").invoke_cancelled();
    assert!(app.ui.torrent_dialog.borrow().is_none());
    pump(1200);
    assert_eq!(count(), before, "Cancel added the torrent");

    // Something that is not a torrent: said, and no dialog.
    app.ui.pending.borrow_mut().push(AddTorrentSource::TorrentFileBytes(b"not a torrent".to_vec()));
    super::show_next_pending(&app.ui);
    assert!(app.ui.torrent_dialog.borrow().is_none());
    assert!(app.toast().starts_with(&app.tr("add_torrent_failed")) && app.w.get_toast_error());

    // File > Add torrent, the picker answered by the test.
    let file_path = app.root.join("not-added.torrent");
    std::fs::write(&file_path, make(&other, TorrentVersion::V1)).unwrap();
    picks(&[&file_path]);
    app.w.invoke_action("add-torrent".into());
    let add = dialog(&app.ui.torrent_dialog, "the Add dialog from the picker");
    assert_eq!(add.get_torrent_name(), "Not Added");
    add.invoke_cancelled();

    // Named on the command line with "skip the dialog" on: straight in.
    app.ui.cfg.set("skip_add_torrent_dialog", &true);
    super::handle_params(&app.ui, &[file_path.to_string_lossy().into_owned()]);
    assert!(app.ui.torrent_dialog.borrow().is_none(), "the dialog came up though it is to be skipped");
    until("the argv torrent", || app.ui.session.torrents(&Default::default()).iter().any(|t| t.name == "Not Added"));
    app.ui.cfg.set("skip_add_torrent_dialog", &false);

    // Add magnet: a link on the clipboard is filled in; text with no link in
    // it leaves the dialog up; a link goes on to the Add dialog and in.
    *super::CLIPBOARD.lock().unwrap() = format!("copied from a page\n{MAGNET_B}\n");
    app.w.invoke_action("add-magnet".into());
    let magnet = dialog(&app.ui.magnet_dialog, "Add magnet");
    assert_eq!(magnet.get_links(), MAGNET_B, "the clipboard's link was not filled in");
    magnet.set_links("nothing to see".into());
    magnet.invoke_accepted();
    assert!(magnet.window().is_visible(), "a box with no link in it closed");
    magnet.set_links(MAGNET_B.into());
    magnet.invoke_accepted();
    assert!(!magnet.window().is_visible());
    let add = dialog(&app.ui.torrent_dialog, "the Add dialog for a magnet");
    assert!(add.get_torrent_name().contains("Magnet B"), "{}", add.get_torrent_name());
    add.invoke_accepted();
    until("the magnet to be added", || app.ui.session.exists("2222222222222222222222222222222222222222"));
}

/// File > Create: what the dialog is told is what the .torrent holds.
fn creating(app: &App) {
    app.w.invoke_action("create".into());
    let create = dialog(&app.ui.create_dialog, "Create torrent");
    let missing = app.root.join("no such folder");
    create.set_source(missing.to_string_lossy().as_ref().into());
    create.invoke_accepted();
    assert!(create.get_status().contains("no such folder") && !create.get_busy());

    let source = folder(&app.root.join("made").join("Create Me"));
    let output = app.root.join("created.torrent");
    // Browse fills the field, from the picker's answer.
    picks(&[&source]);
    create.invoke_pick_folder();
    assert_eq!(Path::new(create.get_source().as_str()), source);
    create.set_trackers("udp://127.0.0.1:9/announce\n\n".into());
    create.set_comment("made in a test".into());
    create.set_private(true);
    create.set_piece_length_index(1);
    create.set_version_index(0);
    create.set_add_to_session(true);
    picks(&[&output]);
    create.invoke_accepted();
    assert!(create.get_busy(), "hashing did not start");
    until("the torrent to be written", || !create.window().is_visible());

    let bytes = std::fs::read(&output).expect("no .torrent was written");
    let parsed = crate::ui::torrentfile::parse(&bytes).unwrap();
    assert_eq!(parsed.name, "Create Me");
    assert_eq!(parsed.files.iter().filter(|f| !f.padding).count(), 3);
    let has = |needle: &str| bytes.windows(needle.len()).any(|w| w == needle.as_bytes());
    assert!(has("7:privatei1e"), "not private");
    assert!(has("made in a test"), "no comment");
    assert!(has("udp://127.0.0.1:9/announce"), "no tracker");
    assert!(has("12:piece lengthi65536e"), "not the piece size picked");
    assert!(!has("file tree"), "a v2 tree in a v1 torrent");
    // Added, seeding from where it was made.
    until("the new torrent to seed", || {
        app.ui.session.torrents(&Default::default()).iter().any(|t| t.name == "Create Me" && t.progress >= 1.0)
    });
}

/// A recheck that turns up a finished download raises the desktop
/// notification, when notifications are on.
fn completion(app: &App) {
    app.ui.cfg.set(crate::core::toast::ENABLED_KEY, &true);
    let iso = app.select("distro.iso");
    let path = app.root.join("data").join("distro.iso");
    let original = std::fs::read(&path).unwrap();
    app.w.invoke_action("pause".into());
    until("the pause", || app.ui.session.torrent(&iso).is_some_and(|t| t.paused));
    let mut damaged = original.clone();
    damaged[100_000] ^= 0xFF;
    std::fs::write(&path, &damaged).unwrap();
    app.w.invoke_action("recheck".into());
    until("the recheck to find the damage", || {
        app.ui.session.torrent(&iso).is_some_and(|t| t.progress < 1.0 && t.state != State::CheckingFiles)
    });
    // Long enough for the session's once-a-second scan to see it unfinished:
    // a completion is a change it has watched happen.
    pump(3000);
    std::fs::write(&path, &original).unwrap();
    app.w.invoke_action("recheck".into());
    app.w.invoke_action("resume".into());
    let shown = (app.tr("download_complete"), String::from("distro.iso"));
    until("the completion notification", || crate::core::toast::SHOWN.lock().unwrap().contains(&shown));
}

/// Rename (and its folder), Move, and Remove with and without the data.
fn rename_move_and_remove(app: &App) {
    let photos = app.select("Holiday Photos");
    app.w.invoke_action("rename".into());
    let rename = dialog(&app.ui.rename_dialog, "Rename");
    assert_eq!(rename.get_new_name(), "Holiday Photos");
    assert!(rename.get_can_rename_folder());
    rename.set_new_name("   ".into());
    rename.invoke_accepted();
    assert!(rename.window().is_visible(), "an empty name was taken");
    rename.set_new_name("Holiday 2026".into());
    rename.set_rename_folder(true);
    rename.invoke_accepted();
    until("the rename", || app.ui.session.torrent(&photos).is_some_and(|t| t.name == "Holiday 2026"));
    let data = app.root.join("data");
    until("the folder rename", || data.join("Holiday 2026").join("a.bin").exists());
    assert!(!data.join("Holiday Photos").exists(), "the old folder is still there");

    // Move, to the folder the picker answers with.
    let iso = app.select("distro.iso");
    let moved = app.root.join("moved");
    std::fs::create_dir_all(&moved).unwrap();
    picks(&[&moved]);
    app.w.invoke_action("move".into());
    until("the move", || moved.join("distro.iso").exists() && app.ui.session.torrent(&iso).is_some_and(|t| Path::new(&t.save_path) == moved));
    assert!(!data.join("distro.iso").exists(), "the file was copied, not moved");

    // From the context menu, confirmed: Cancel keeps it, Remove removes it.
    app.ui.cfg.set(super::CONFIRM_REMOVE_KEY, &true);
    let movie = app.select("Open Movie");
    app.w.invoke_remove_confirm(false);
    dialog(&app.ui.remove_dialog, "the remove question").invoke_cancelled();
    pump(300);
    assert!(app.ui.session.exists(&movie), "Cancel removed it");
    app.w.invoke_remove_confirm(false);
    let confirm = dialog(&app.ui.remove_dialog, "the remove question");
    assert_eq!(confirm.get_subject(), "Open Movie");
    assert_eq!(confirm.get_secondary_text(), "", "a choice was offered after the menu had made it");
    confirm.invoke_chosen(false, false);
    until("the removal", || !app.ui.session.exists(&movie));
    assert!(app.root.join("source").join("Open Movie").join("a.bin").exists());

    // Delete on the keyboard offers both; the second takes the data.
    app.select("distro.iso");
    until("the main window to be unblocked", || !app.ui.blocked.get());
    app.key(Key::Delete.into());
    let confirm = dialog(&app.ui.remove_dialog, "the Delete key's question");
    assert!(!confirm.get_secondary_text().is_empty(), "Delete did not offer both");
    confirm.invoke_chosen(true, true);
    until("the removal with data", || !app.ui.session.exists(&iso) && !moved.join("distro.iso").exists());
    assert!(!app.ui.cfg.get_bool(super::CONFIRM_REMOVE_KEY));

    // Not asked any more: gone at once, its data kept.
    let season = app.select("Season 1");
    app.w.invoke_remove_confirm(false);
    assert!(closed(&app.ui.remove_dialog), "asked though told not to");
    until("the removal without asking", || !app.ui.session.exists(&season));
}

/// Preferences: Cancel changes nothing; Ok stores every tab and applies it -
/// except a web interface that cannot start, which keeps the dialog open on
/// its tab with the reason.
fn preferences(app: &App) {
    let cfg = &app.ui.cfg;
    let index = |locale: &str| app.ui.tr.borrow().languages().iter().position(|l| l.locale == locale).unwrap() as i32;

    app.w.invoke_action("preferences".into());
    let prefs = dialog(&app.ui.prefs_dialog, "Preferences");
    let was = cfg.get_bool("ui.speed_in_title");
    prefs.set_speed_in_title(!was);
    prefs.set_theme_index(2);
    prefs.invoke_cancelled();
    until("Preferences to close", || closed(&app.ui.prefs_dialog));
    assert_eq!(cfg.get_bool("ui.speed_in_title"), was, "Cancel saved");
    assert_ne!(cfg.get_string("theme_id").as_deref(), Some("dark"), "Cancel saved");

    app.w.invoke_action("preferences".into());
    let prefs = dialog(&app.ui.prefs_dialog, "Preferences");
    assert_eq!(prefs.get_speed_in_title(), was, "a reopened Preferences kept what Cancel threw away");
    let english = app.w.global::<Cols>().get_titles().row_data(0).unwrap();
    let saves = app.root.join("saves");
    std::fs::create_dir_all(&saves).unwrap();
    picks(&[&saves]);
    prefs.invoke_browse_save_path();
    assert_eq!(Path::new(prefs.get_save_path().as_str()), saves);
    prefs.set_speed_in_title(true);
    prefs.set_theme_index(2);
    prefs.set_close_action_index(1);
    prefs.set_alt_download_limit("123".into());
    prefs.set_schedule_from("07:30".into());
    let schedule_to = cfg.get_int("speed.schedule_to");
    let low_disk = cfg.get_int("pause_on_low_disk_space_limit");
    prefs.set_schedule_to("half past".into());
    prefs.invoke_schedule_day_toggled(0, false);
    prefs.set_share_ratio_limit("1.5".into());
    prefs.set_seed_time_limit("90".into());
    prefs.set_active_limit("7".into());
    prefs.set_low_disk_limit("lots".into());
    let mut colors: Vec<SharedString> = prefs.get_state_color_texts().iter().collect();
    colors[0] = "A371F7".into();
    prefs.set_state_color_texts(slint::ModelRc::new(slint::VecModel::from(colors)));
    prefs.set_language_index(index("nl-NL"));
    // The web interface switched on with no password: warned, and refused.
    prefs.set_web_enabled(true);
    prefs.set_web_password(SharedString::new());
    prefs.invoke_web_changed();
    assert_eq!(prefs.get_web_warning(), app.ui.tr.borrow().i18n("web_needs_password"));
    prefs.set_current_tab(0);
    prefs.invoke_accepted();

    assert!(prefs.window().is_visible(), "closed over a web interface that did not start");
    assert_eq!(prefs.get_current_tab(), super::WEB_TAB, "the reason is not on screen");
    assert!(!prefs.get_web_status_ok() && !prefs.get_web_status().is_empty());
    // Everything else was stored all the same...
    assert!(cfg.get_bool("ui.speed_in_title"));
    assert_eq!(cfg.get_string("theme_id").as_deref(), Some("dark"));
    assert_eq!(cfg.get_persistent("ui.close_action").as_deref(), Some("minimize"));
    assert_eq!(Path::new(&cfg.get_string("default_save_path").unwrap()), saves);
    assert_eq!(cfg.get_int("speed.alt_download_rate"), Some(123));
    assert_eq!(cfg.get_int("speed.schedule_from"), Some(450));
    assert_eq!(cfg.get_int("speed.schedule_to"), schedule_to, "a time that is not one was stored");
    assert_eq!(cfg.get_int("pause_on_low_disk_space_limit"), low_disk, "a number that is not one was stored");
    assert_eq!(cfg.get_int("speed.schedule_days"), Some(126));
    assert_eq!(cfg.get_int("libtorrent.share_ratio_limit"), Some(150));
    assert_eq!(cfg.get_int("queue.seed_time_limit"), Some(90));
    assert_eq!(cfg.get_int("libtorrent.active_limit"), Some(7));
    let downloading = crate::cli::find("color-downloading").unwrap().key;
    assert_eq!(cfg.get_string(downloading).as_deref(), Some("#a371f7"), "the colour was not stored normalised");
    assert!(cfg.get_bool("webui.enabled"));
    // ...and applied: the theme, the language and the title.
    assert_eq!(app.w.get_theme_id(), "dark");
    assert_eq!(app.ui.tr.borrow().get_locale(), "nl-NL");
    assert_ne!(app.w.global::<Cols>().get_titles().row_data(0).unwrap(), english, "the columns kept their English captions");
    app.tick();
    assert_ne!(app.w.get_window_title(), super::window_title(), "no speeds in the title");

    // Off again, back to English, and the renderer changed: Ok closes, and
    // asks about restarting - "Cancel" there takes the renderer back.
    prefs.set_web_enabled(false);
    prefs.set_language_index(index("en-US"));
    let renderer = cfg.get_string("ui.renderer").unwrap_or_default();
    prefs.set_renderer_index(1);
    prefs.invoke_accepted();
    assert!(!prefs.window().is_visible());
    assert_eq!(app.w.global::<Cols>().get_titles().row_data(0).unwrap(), english);
    let restart = dialog(&app.ui.restart_prompt, "the restart question");
    restart.invoke_other();
    assert_eq!(cfg.get_string("ui.renderer").unwrap_or_default(), renderer);
    assert!(!super::RESTART.load(std::sync::atomic::Ordering::Relaxed));
    // The session was rebuilt with the new settings; its torrents come back.
    until("the torrents after the rebuild", || app.ui.session.torrents(&Default::default()).iter().any(|t| t.name == "Create Me" && t.progress >= 1.0));

    // Export, change something, import: it comes back, dialog and all.
    app.w.invoke_action("preferences".into());
    let prefs = dialog(&app.ui.prefs_dialog, "Preferences");
    let file = app.root.join("settings.json");
    picks(&[&file]);
    prefs.invoke_export_settings();
    assert!(file.exists());
    assert_eq!(prefs.get_db_note(), app.tr("settings_exported"));
    cfg.set("ui.speed_in_title", &false);
    picks(&[&file]);
    prefs.invoke_import_settings();
    assert!(!prefs.get_db_note_bad(), "{}", prefs.get_db_note());
    assert!(cfg.get_bool("ui.speed_in_title"), "the import did not restore the setting");
    assert!(prefs.get_speed_in_title(), "the dialog still shows what the import replaced");
    prefs.invoke_cancelled();
    until("Preferences to close", || closed(&app.ui.prefs_dialog));
}

/// A plugin as an author would write it: every surface, each answering what
/// reached it in its status line, and a search engine.
const ECHO: &str = r#"-- permissions: read, ui, search
ui_window("Echo")
ui_input("Say")
ui_buttons({ { id = "go", label = "Go" } })
ui_groups({ { id = "g1", title = "Group" } })
ui_rows({ { id = "r1", title = "Row" } })
ui_menu("Echo", { { id = "m1", label = "Menu item" } })
ui_torrent_menu({ { id = "t1", label = "Torrent item" } })
ui_file_menu({ { id = "f1", label = "File item" } })
ui_status_bar("Echo ready")
search_engine("Echo engine", { "tv" })

function say(text) ui_status(text) end
function on_ui_button(id, input) say("button " .. id .. " " .. input) end
function on_ui_row(id) say("row " .. id) end
function on_ui_group(id) say("group " .. id) end
function on_ui_menu(id) say("menu " .. id) end
function on_torrent_menu(id, hashes) say("torrent " .. id .. " " .. table.concat(hashes, ",")) end
function on_file_menu(id, hash, index, name) say("file " .. id .. " " .. name) end
function on_ui_configure() ui_form("cfg", "Settings", { { id = "nick", label = "Nick", value = "old" } }) end
function on_ui_form(id, values) say("form " .. id .. " " .. values.nick) ui_form("cfg", "", {}) end
function on_ui_form_cancel(id) say("cancelled " .. id) ui_form("cfg", "", {}) end
function on_search(query, category)
    search_results({
        { name = "Few seeds " .. query, link = "magnet:?xt=urn:btih:3333333333333333333333333333333333333333&dn=Hit", size = 10, seeds = 1, desc_link = "https://example.invalid/1" },
        { name = "Many seeds", link = "magnet:?xt=urn:btih:4444444444444444444444444444444444444444", size = 30, seeds = 99 },
        { name = "Some seeds", link = "magnet:?xt=urn:btih:5555555555555555555555555555555555555555", size = 20, seeds = 5 },
    })
end
"#;

fn plugins_and_search(app: &App) {
    // Installed from a file through Preferences, approved there, loaded.
    let file = app.root.join("echo.lua");
    std::fs::write(&file, ECHO).unwrap();
    app.w.invoke_action("preferences".into());
    let prefs = dialog(&app.ui.prefs_dialog, "Preferences");
    prefs.set_plugins_enabled(true);
    app.ui.cfg.set(crate::plugins::ENABLED_KEY, &true);
    picks(&[&file]);
    prefs.invoke_install_plugin_file();
    assert_eq!(prefs.get_plugin_install_status(), app.ui.tr.borrow().i18n_args("plugins_installed", &["echo"]));
    let row = || prefs.get_plugins().iter().position(|p| p.name == "echo").expect("the plugin is not listed");
    assert!(prefs.get_plugins().row_data(row()).unwrap().needs_approval, "it was let in without approval");
    prefs.invoke_approve_plugin(row() as i32);
    assert!(!prefs.get_plugins().row_data(row()).unwrap().needs_approval);
    prefs.invoke_toggle_plugin(row() as i32, true);
    prefs.invoke_accepted();
    until("the plugin to load", || {
        app.tick();
        app.w.get_plugin_status().contains("Echo ready")
    });

    // Its window: each control reaches the script, which answers in its
    // status line. Re-installed each wait: the presenter is process-wide and
    // another test may have swapped in its own.
    let window = || super::pluginwindow::opened("echo");
    super::pluginwindow::open("echo");
    until("the plugin's window", || window().is_some());
    let own = window().unwrap();
    assert_eq!(own.get_window_title(), "Echo");
    let says = |what: &str, own: &super::PluginWindow| {
        until(what, || {
            super::pluginwindow::install(&app.w);
            own.get_status() == what
        });
    };
    own.invoke_button_pressed("go".into(), "hello".into());
    says("button go hello", &own);
    own.invoke_row_activated("r1".into());
    says("row r1", &own);
    own.invoke_group_activated("g1".into());
    says("group g1", &own);

    // Its dropdown in the menu bar.
    super::pluginwindow::install(&app.w);
    let menus: Vec<String> = app.w.get_plugin_menu_titles().iter().map(|t| t.to_string()).collect();
    let at = menus.iter().position(|t| t == "Echo").expect("no Echo menu") as i32;
    app.w.invoke_open_plugin_menu(at);
    assert_eq!(app.w.get_plugin_menu_items().row_data(0).map(|b| b.id), Some("m1".into()));
    app.w.set_open_plugin(at);
    app.w.invoke_activate_plugin_menu("m1".into());
    says("menu m1", &own);

    // Its torrent and file menu items, with what they were used on.
    let hash = app.select("Create Me");
    app.tick();
    assert!(app.w.get_torrent_menu_items().iter().any(|i| i.id == "t1"));
    app.w.invoke_torrent_menu_activated("echo".into(), "t1".into());
    says(&format!("torrent t1 {hash}"), &own);
    app.w.invoke_file_menu_activated("echo".into(), "f1".into(), 0, "a.bin".into());
    says("file f1 a.bin", &own);

    // Configure, from Preferences: the plugin answers with a form; Save sends
    // what was typed, Cancel says so.
    app.w.invoke_action("preferences".into());
    let prefs = dialog(&app.ui.prefs_dialog, "Preferences");
    prefs.invoke_configure_plugin(row() as i32);
    until("the plugin's form", || {
        super::pluginwindow::install(&app.w);
        own.get_form_id() == "cfg"
    });
    let fields = own.get_fields();
    let mut nick = fields.row_data(0).unwrap();
    assert_eq!(nick.value, "old");
    nick.value = "new".into();
    fields.set_row_data(0, nick);
    own.invoke_form_saved();
    says("form cfg new", &own);
    prefs.invoke_configure_plugin(row() as i32);
    until("the form again", || {
        super::pluginwindow::install(&app.w);
        own.get_form_id() == "cfg"
    });
    own.invoke_form_cancelled();
    says("cancelled cfg", &own);
    prefs.invoke_cancelled();
    own.invoke_closed();
    assert!(!own.window().is_visible());

    // The Search window: the engine is offered, its results arrive, sort,
    // and a download goes in.
    super::searchwindow::open(&app.ui);
    let search = super::searchwindow::show_hits(Vec::new()).expect("the Search window did not open");
    assert!(search.get_engines().iter().any(|e| e == "Echo engine"));
    search.set_query("linux".into());
    search.invoke_search();
    let names = || search.get_rows().iter().map(|r| r.name.to_string()).collect::<Vec<_>>();
    until("the results", || names().len() == 3 && !search.get_running());
    assert_eq!(names()[0], "Few seeds linux");
    // Seeds, most first; a second click, fewest first.
    search.invoke_sort(2);
    assert_eq!(names(), ["Many seeds", "Some seeds", "Few seeds linux"]);
    search.invoke_sort(2);
    assert_eq!(names(), ["Few seeds linux", "Some seeds", "Many seeds"]);
    search.invoke_open_page(0);
    assert!(opened("https://example.invalid/1"));
    search.invoke_download(0);
    assert_eq!(search.get_status(), app.ui.tr.borrow().i18n_args("search_downloading", &["Few seeds linux"]));
    until("the hit to be added", || app.ui.session.exists(SEARCH_HIT));
    let _ = search.hide();

    // Switched off in Preferences: its surfaces go with it.
    app.w.invoke_action("preferences".into());
    let prefs = dialog(&app.ui.prefs_dialog, "Preferences");
    prefs.invoke_toggle_plugin(row() as i32, false);
    prefs.invoke_accepted();
    assert!(crate::plugins::disabled(&app.ui.cfg).contains("echo"), "the untick was not stored");
    until("the plugin's surfaces to go", || {
        app.tick();
        !app.w.get_plugin_status().contains("Echo ready")
    });
    app.ui.cfg.set(crate::plugins::ENABLED_KEY, &false);
    crate::plugins::reload(app.ui.session.clone(), app.ui.cfg.clone(), app.ui.env.clone());
}

/// The smaller windows and questions: update reports, the encryption
/// question, About, and closing the main window.
fn prompts(app: &App) {
    // A finished update check, as the checker leaves it in the slot.
    let report = |update: Option<crate::updatechecker::UpdateInfo>, error: Option<String>| {
        *app.ui.update_slot.lock().unwrap() = Some(crate::updatechecker::Report { update, error, manual: true });
        pump(1100);
    };
    report(None, Some(String::from("offline")));
    assert_eq!(app.toast(), app.tr("update_check_failed"));
    assert!(app.w.get_toast_error());
    report(None, None);
    assert_eq!(app.toast(), app.tr("no_update_available"));
    report(Some(crate::updatechecker::UpdateInfo { version: "9.9.9".into(), url: "https://example.invalid/r".into() }), None);
    let update = dialog(&app.ui.update_dialog, "the update window");
    assert_eq!(update.get_new_version(), "9.9.9");
    update.invoke_ignore();
    assert_eq!(app.ui.cfg.get_string("update_checks.ignored_version").as_deref(), Some("9.9.9"));
    report(Some(crate::updatechecker::UpdateInfo { version: "9.9.9".into(), url: "https://example.invalid/r".into() }), None);
    dialog(&app.ui.update_dialog, "the update window").invoke_download();
    assert!(opened("https://example.invalid/r"));

    // The encryption question, answered "not now": asked once, never again.
    app.ui.cfg.set("database.encryption_prompted", &false);
    super::open_db_prompt(&app.ui);
    dialog(&app.ui.db_prompt, "the encryption question").invoke_chosen(false);
    assert!(app.ui.cfg.get_bool("database.encryption_prompted"));
    assert!(!app.ui.db.is_encrypted());

    // About's links, and the command-line help.
    app.w.invoke_action("about".into());
    let about = dialog(&app.ui.about_dialog, "About");
    about.invoke_open_website();
    about.invoke_open_developer();
    assert!(opened(super::WEBSITE) && opened(super::DEVELOPER_URL));
    about.invoke_closed();
    app.w.invoke_action("cli-help".into());
    assert!(dialog(&app.ui.cli_help_dialog, "Command line").get_text().contains("--"));

    // Closing the window: with a tray and no answer kept, it asks.
    let cfg = &app.ui.cfg;
    let close = || app.w.window().dispatch_event(WindowEvent::CloseRequested);
    cfg.set("show_in_notification_area", &true);
    cfg.set_persistent("ui.close_action", "ask");
    close();
    let ask = dialog(&app.ui.close_prompt, "the close question");
    assert!(app.w.window().is_visible(), "closed before the answer");
    ask.invoke_cancelled();
    assert!(app.w.window().is_visible());
    // Minimise, remembered: hidden, and not asked again.
    until("the close question to go", || closed(&app.ui.close_prompt));
    close();
    dialog(&app.ui.close_prompt, "the close question").invoke_chosen(false, true);
    assert!(!app.w.window().is_visible(), "Minimise did not hide the window");
    assert_eq!(cfg.get_persistent("ui.close_action").as_deref(), Some("minimize"));
    app.w.show().unwrap();
    until("the close question to go", || closed(&app.ui.close_prompt));
    assert_eq!(super::request_close(&app.w, &app.ui), slint::CloseRequestResponse::HideWindow);
    assert!(closed(&app.ui.close_prompt), "asked again after being told");
    // With no tray there is nothing to hide into: closing is exiting, which
    // here only ends the script's event loop - a no-op.
    cfg.set("show_in_notification_area", &false);
    assert_eq!(super::request_close(&app.w, &app.ui), slint::CloseRequestResponse::HideWindow);
    assert!(closed(&app.ui.close_prompt));
}

// --- the test --------------------------------------------------------------------

#[test]
fn the_desktop_window_does_what_its_controls_say() {
    // A seeding folder, a seeding single file, and a folder added stopped
    // with nothing downloaded.
    let mut live = Live::start("ui-behaviour");
    let photos = folder(&live.data().join("Holiday Photos"));
    live.seed(&photos, TorrentVersion::V1);
    let iso = live.data().join("distro.iso");
    std::fs::write(&iso, (0..300_000u32).map(|i| (i % 251) as u8).collect::<Vec<u8>>()).unwrap();
    live.seed(&iso, TorrentVersion::V1);
    let movie = folder(&live.root.join("source").join("Open Movie"));
    let empty = live.root.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    live.add(make(&movie, TorrentVersion::V1), &empty, false);

    let root = live.root.clone();
    run_scripted(&mut live, move || script(root));
}

/// Issue #56: the Peers tab sorts numbers by value, not by their text, and
/// descending reverses it.
#[test]
fn peers_sort_by_value() {
    let peer = |addr: &str, fetched: u64, progress: f32| {
        let p = session::PeerEntry {
            addr: addr.into(),
            state: "live".into(),
            fetched_bytes: fetched,
            pieces: 0,
            uploaded_bytes: 0,
            connection: "tcp".into(),
            client: String::new(),
            progress,
        };
        (p, (None, String::new()))
    };
    let mut peers = vec![
        peer("10.0.0.9:6881", 900, 0.5),
        peer("10.0.0.10:6881", 10_000, 0.25),
        peer("9.0.0.1:6881", 50, 1.0),
    ];
    let addrs = |p: &[(session::PeerEntry, (Option<String>, String))]| {
        p.iter().map(|(p, _)| p.addr.clone()).collect::<Vec<_>>()
    };
    super::sort_peers(&mut peers, 0, true);
    assert_eq!(addrs(&peers), ["9.0.0.1:6881", "10.0.0.9:6881", "10.0.0.10:6881"]);
    super::sort_peers(&mut peers, 3, false);
    assert_eq!(addrs(&peers), ["10.0.0.10:6881", "10.0.0.9:6881", "9.0.0.1:6881"]);
    super::sort_peers(&mut peers, 7, true);
    assert_eq!(addrs(&peers), ["10.0.0.10:6881", "10.0.0.9:6881", "9.0.0.1:6881"]);
}
