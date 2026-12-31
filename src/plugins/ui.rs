// What a plugin is allowed to put on screen.
//
// Three surfaces, each opted into from the script and none of them appearing
// unless it asks:
//
//   - a menu of its own in the main window's menu bar, titled by the plugin
//   - a window: a list, a text field and a row of buttons
//   - a Configure button on its row in Preferences, for a plugin that needs
//     setting up before it can do anything useful
//
// Deliberately not a layout language. The vocabulary is fixed so a plugin says
// what goes in its surfaces and NanoTorrent decides how they look - which is
// what stops a script drawing something that passes for part of the client.
// Widening this later is easy; narrowing it once plugins depend on it is not.
//
// Two threads meet here. The plugin host owns the engines and writes the state;
// the Slint event loop reads it and sends clicks back. Neither calls into the
// other directly: the host writes and asks for a repaint, the UI reads and
// posts an event. That is why this module holds plain data and no Slint types.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// One line in a plugin's list.
/// Serialized as-is for the web interface, field for field.
#[derive(Clone, Default, serde::Serialize)]
pub struct Row {
    /// Handed back to `on_ui_row`. The plugin's own identifier - a feed URL, a
    /// torrent hash, whatever it needs to act on the click.
    pub id: String,
    pub title: String,
    pub subtitle: String,
    /// Drawn as the current one. The plugin decides what is selected, because
    /// the plugin is what the selection means something to - the window does
    /// not track it, so a reload cannot leave the two disagreeing.
    pub selected: bool,
}

/// One control on a plugin's form.
///
/// The window offers a single text field, which is enough to add a feed and
/// nowhere near enough to edit a rule with eight settings on it. A form is the
/// answer: the plugin describes the controls it wants, the window draws them,
/// and the values come back in one go.
/// Serialized as-is for the web interface, field for field.
#[derive(Clone, Default, serde::Serialize)]
pub struct Field {
    /// The key this field's value arrives under.
    pub id: String,
    pub label: String,
    /// "text", "check", "choice", "number" or "file". Anything else is drawn
    /// as text, which is the harmless reading of a typo.
    ///
    /// "file" is a text box with a Browse button beside it. The box is not
    /// read-only: a path can still be typed or pasted, which is the only way
    /// to fill one in from the web interface, where there is no native dialog
    /// to open.
    pub kind: String,
    pub value: String,
    /// The entries of a "choice". Ignored by every other kind.
    pub options: Vec<String>,
    /// A line of explanation under the control. Empty draws none.
    pub hint: String,
    /// A checkbox with settings of its own: a gear after it, which calls
    /// `on_ui_form_configure(form_id, field_id, values)`. Ignored by every
    /// other kind.
    pub configure: bool,
}

/// Everything the UI knows about one plugin.
///
/// Serialised as the web interface's view of its window and form. The menus
/// and the icon are left out: the browser gets those from other endpoints, or
/// not at all.
#[derive(Clone, Default, serde::Serialize)]
pub struct PluginUi {
    // ---- its window ----------------------------------------------------
    /// Empty until the plugin calls `ui_window`, which is also what decides
    /// whether it has a window at all.
    pub title: String,
    /// One line under the list. Where a plugin says "checked 4 feeds, 2 new".
    pub status: String,
    /// Placeholder for the text field. Empty means no field at all.
    pub placeholder: String,
    /// `(id, label)` pairs, drawn left to right.
    pub buttons: Vec<(String, String)>,
    /// An optional upper list, above the main one: the things the main list is
    /// showing the contents OF. Empty means one list, as before.
    pub groups: Vec<Row>,
    pub rows: Vec<Row>,

    // ---- its form ------------------------------------------------------
    /// Non-empty while a form is open, and handed back with the values so a
    /// plugin with several forms knows which one was filled in. The form
    /// replaces the lists rather than sitting beside them: it is a different
    /// thing to be doing, and half a list behind a form is neither.
    pub form_id: String,
    pub form_title: String,
    pub fields: Vec<Field>,

    // ---- its menu ------------------------------------------------------
    /// The dropdown's name in the menu bar. Empty falls back to the plugin's
    /// own name, so a plugin need not repeat itself.
    #[serde(skip)]
    pub menu_title: String,
    /// `(id, label)` pairs. Empty means no dropdown: a menu with no items is
    /// a title that opens onto nothing.
    #[serde(skip)]
    pub menu_items: Vec<(String, String)>,

    // ---- its items on the file context menu ----------------------------
    /// `(id, label)` pairs offered when a file is right-clicked in a torrent's
    /// details panel. Empty means the plugin adds nothing there, which is the
    /// default and what every plugin written before this did.
    #[serde(skip)]
    pub file_menu: Vec<(String, String)>,

    // ---- its items on the torrent list's context menu ------------------
    /// `(id, label)` pairs offered when torrents are right-clicked in the
    /// list. The click hands back every selected torrent, not just one.
    #[serde(skip)]
    pub torrent_menu: Vec<(String, String)>,

    // ---- a line of its own in the status bar ---------------------------
    /// Short text shown in the main window's status bar, after the client's
    /// own figures. Empty shows nothing.
    #[serde(skip)]
    pub status_bar: String,

    // ---- a section in the details panel --------------------------------
    /// The heading of the plugin's section on the details panel's Plugins
    /// tab. Empty means it has none, and the tab only exists while some
    /// plugin has one.
    #[serde(skip)]
    pub details_title: String,
    /// Which torrent `details_rows` describe. Rows for any other torrent are
    /// not shown: they are an answer to a question nobody is asking now.
    #[serde(skip)]
    pub details_hash: String,
    /// `(label, value)` lines.
    #[serde(skip)]
    pub details_rows: Vec<(String, String)>,

    // ---- a column in the torrent list ------------------------------------
    /// The caption of the plugin's column. Empty means it has none.
    #[serde(skip)]
    pub column_title: String,
    /// Info hash to the text in the plugin's column for that torrent.
    #[serde(skip)]
    pub column_values: BTreeMap<String, String>,

    /// The plugin's own icon, as SVG path data on a 16x16 grid.
    ///
    /// One string drives both front ends - Slint's `Path { commands: }` and the
    /// web's `<svg><path d="">` read the same syntax - so a plugin declares its
    /// icon once and it is sharp at any size in either, and takes its colour
    /// from the theme rather than carrying its own.
    ///
    /// Empty means the plugin never called `ui_icon`, and the front ends fall
    /// back to its initial.
    #[serde(skip)]
    pub icon: String,

    // ---- its settings --------------------------------------------------
    /// The plugin says it needs setting up before it will do anything useful,
    /// so Preferences offers a Configure button on its row.
    pub configurable: bool,
}

impl PluginUi {
    /// A plugin has a window once it has named one - or while a form it put up
    /// is open, so a plugin whose only surface is its settings needs no
    /// window of its own (and Preferences no Open button that opens nothing).
    pub fn has_window(&self) -> bool {
        !self.title.is_empty() || !self.form_id.is_empty()
    }
}

/// Which front end a click came from.
///
/// Carried because `ui_show()` means "put my window on screen", and whose
/// screen that is depends entirely on who clicked. A plugin has no way to know
/// and no business knowing; the host does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Origin {
    /// The desktop window on this machine.
    Desktop,
    /// A browser talking to the web interface - possibly on another machine,
    /// possibly belonging to someone else.
    Web,
}

thread_local! {
    /// Where the event currently being handled came from.
    ///
    /// A thread-local rather than an argument because it has to be readable
    /// from inside a host function the plugin calls, several frames down, and
    /// every handler runs on the plugin host's own thread.
    static ORIGIN: std::cell::Cell<Origin> = const { std::cell::Cell::new(Origin::Desktop) };
}

/// Run `f` with `origin` recorded as the source of the event being handled.
pub fn with_origin<T>(origin: Origin, f: impl FnOnce() -> T) -> T {
    /// Restores the previous origin however `f` leaves - a plugin handler that
    /// panics must not leave every later event looking like it came from a
    /// browser.
    struct Restore(Origin);
    impl Drop for Restore {
        fn drop(&mut self) {
            ORIGIN.with(|o| o.set(self.0));
        }
    }

    let _restore = Restore(ORIGIN.with(|o| o.replace(origin)));
    f()
}

/// A click, on its way back to the plugin that drew it.
///
/// Also what the browser may send back, tagged by `kind`: named variants
/// rather than free-form, so a request cannot invent an event the desktop
/// window could not raise. The web layer fills in `plugin` from the URL.
#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum UiEvent {
    Row { plugin: String, id: String },
    /// A row in the upper list.
    Group { plugin: String, id: String },
    Button {
        plugin: String,
        id: String,
        #[serde(default)]
        input: String,
    },
    /// An item in the plugin's own menu-bar dropdown.
    Menu { plugin: String, id: String },
    /// One of the plugin's items on a file's context menu, with the file it
    /// was used on. The plugin is told what was clicked AND what it was
    /// clicked on, so it needs no state between drawing the menu and the
    /// click landing.
    FileMenu {
        plugin: String,
        id: String,
        hash: String,
        index: i64,
        #[serde(default)]
        name: String,
    },
    /// A form was saved. `values` is field id to value; a checkbox is "1" or
    /// the empty string, so every value is a string and a plugin reads them
    /// the same way whatever the control was.
    Form {
        plugin: String,
        id: String,
        #[serde(default)]
        values: Vec<(String, String)>,
    },
    /// A form was dismissed without saving.
    #[serde(rename = "formcancel")]
    FormCancelled { plugin: String, id: String },
    /// The gear after a checkbox: `field` is whose, and `values` the form as
    /// it stands, so the plugin can come back to it as it was left.
    #[serde(rename = "formconfigure")]
    FormConfigure {
        plugin: String,
        id: String,
        field: String,
        #[serde(default)]
        values: Vec<(String, String)>,
    },
    /// Configure, on the plugin's row in Preferences.
    Configure { plugin: String },
    /// Its window was opened. The plugin's chance to fill it before it is
    /// looked at.
    Opened { plugin: String },
    /// One of the plugin's items on the torrent list's context menu, with
    /// every torrent it was used on.
    #[serde(rename = "torrentmenu")]
    TorrentMenu {
        plugin: String,
        id: String,
        hashes: Vec<String>,
    },
    /// The details panel is showing this torrent and the plugin has a
    /// section there: its chance to fill it in with `ui_details`.
    Details { plugin: String, hash: String },
}

/// The callbacks out of this module, held as `Arc` so they can be lifted out
/// of the lock and called with nothing held.
///
/// That matters: the repaint callback wakes the UI thread, which immediately
/// wants this same lock to read what changed. Calling it while holding the
/// lock is an invitation to a deadlock the day one of these callbacks starts
/// doing something less trivial than posting to a queue.
struct Registry {
    plugins: BTreeMap<String, PluginUi>,
    /// Into the plugin host's loop. A closure rather than a Sender so this
    /// module does not have to know the host's own event type. None until the
    /// host is running, which is the normal state when plugins are off.
    events: Option<Arc<dyn Fn(Origin, UiEvent) + Send + Sync>>,
    /// Set by the Slint side. None in a headless run, which is why every
    /// `ui_*` host function is a no-op there rather than an error.
    repaint: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Put one plugin's window on screen. Separate from `repaint` because
    /// declaring a window and opening it are different acts.
    open: Option<Arc<dyn Fn(String) + Send + Sync>>,
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    plugins: BTreeMap::new(),
    events: None,
    repaint: None,
    open: None,
});

/// Called by the plugin host once its loop is up.
pub fn set_event_sink(sink: impl Fn(Origin, UiEvent) + Send + Sync + 'static) {
    if let Ok(mut reg) = REGISTRY.lock() {
        reg.events = Some(Arc::new(sink));
    }
}

/// Called by the Slint side to say how to ask for a redraw, and how to put a
/// window on screen.
pub fn set_presenter(
    repaint: impl Fn() + Send + Sync + 'static,
    open: impl Fn(String) + Send + Sync + 'static,
) {
    if let Ok(mut reg) = REGISTRY.lock() {
        reg.repaint = Some(Arc::new(repaint));
        reg.open = Some(Arc::new(open));
    }
}

/// Open one plugin's window, or raise it if it is already up.
///
/// Does nothing while handling something a browser did. The web interface
/// opens its own panel for the same plugin, and the two front ends are
/// separate places - a click in a browser is not a request for a window on
/// this machine's desktop.
pub fn show(plugin: &str) {
    if ORIGIN.with(std::cell::Cell::get) == Origin::Web {
        return;
    }
    let open = REGISTRY.lock().ok().and_then(|reg| reg.open.clone());
    if let Some(open) = open {
        open(plugin.to_owned());
    }
}

/// Change one plugin's surfaces, then ask for a repaint.
///
/// The repaint call happens after the lock is released: it hops to the UI
/// thread, which immediately wants the same lock to read what changed.
pub fn update(plugin: &str, edit: impl FnOnce(&mut PluginUi)) {
    {
        let Ok(mut reg) = REGISTRY.lock() else { return };
        edit(reg.plugins.entry(plugin.to_owned()).or_default());
    }
    request_repaint();
}

fn request_repaint() {
    let repaint = REGISTRY.lock().ok().and_then(|reg| reg.repaint.clone());
    if let Some(f) = repaint {
        f();
    }
}

/// What one plugin currently declares, for the UI to draw.
pub fn snapshot(plugin: &str) -> Option<PluginUi> {
    REGISTRY.lock().ok()?.plugins.get(plugin).cloned()
}

/// Every plugin that has declared a window, in a stable order.
///
/// Used by the web interface, which lists the
/// same plugins the desktop menu bar offers and renders their surfaces
/// itself: the surface state lives here, not in the Slint window, so a second
/// renderer costs nothing but the drawing.
pub fn windows() -> Vec<WindowInfo> {
    let Ok(reg) = REGISTRY.lock() else {
        return Vec::new();
    };
    reg.plugins
        .iter()
        .filter(|(_, ui)| ui.has_window())
        .map(|(name, ui)| WindowInfo {
            name: name.clone(),
            title: ui.title.clone(),
            icon: ui.icon.clone(),
        })
        .collect()
}

/// What the front ends need to know about a plugin that has a window.
///
/// A struct rather than the tuple this used to be: three fields were already
/// being read as `|(_, _, c)| *c`, which says nothing about which field that
/// is, and a fourth would have made it guesswork.
#[derive(Clone, Debug)]
pub struct WindowInfo {
    pub name: String,
    pub title: String,
    /// SVG path data, or empty when the plugin declared none.
    pub icon: String,
}

/// Every plugin that has declared a menu, in a stable order - the menu bar.
///
/// `(plugin name, dropdown title)`. A plugin with a title but no items is not
/// listed: a dropdown that opens onto nothing is worse than no dropdown.
pub fn menus() -> Vec<(String, String)> {
    let Ok(reg) = REGISTRY.lock() else {
        return Vec::new();
    };
    reg.plugins
        .iter()
        .filter(|(_, ui)| !ui.menu_items.is_empty())
        .map(|(name, ui)| {
            let title = if ui.menu_title.is_empty() {
                name.clone()
            } else {
                ui.menu_title.clone()
            };
            (name.clone(), title)
        })
        .collect()
}

/// A plugin's name as it belongs in a menu.
///
/// The name is the file stem, so it is whatever the author called the file -
/// `player`, `rss`. Shown raw it reads as a typo next to NanoTorrent's own
/// captions. Only the first letter is touched: `my-tool` stays `My-tool`
/// rather than being guessed at, because a name is the author's to spell.
pub fn display_name(plugin: &str) -> String {
    let mut chars = plugin.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// One plugin's item on a context menu NanoTorrent draws.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct MenuItem {
    /// Who gets the click.
    pub plugin: String,
    /// The plugin's name as it should be read - here rather than in each
    /// surface, so both spell it the same way.
    pub title: String,
    pub id: String,
    pub label: String,
}

/// Every plugin's file-menu items, flattened.
///
/// Ordered by plugin name - the registry is a BTreeMap - so the menu does not
/// reshuffle itself between right-clicks: a menu whose items move is a menu
/// that gets misclicked.
pub fn file_menu_items() -> Vec<MenuItem> {
    flat_items(|ui| &ui.file_menu)
}

/// Every plugin's items on the torrent list's context menu, in plugin-name
/// order like the file menu.
pub fn torrent_menu_items() -> Vec<MenuItem> {
    flat_items(|ui| &ui.torrent_menu)
}

fn flat_items(pick: fn(&PluginUi) -> &Vec<(String, String)>) -> Vec<MenuItem> {
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    reg.plugins
        .iter()
        .flat_map(|(plugin, ui)| {
            pick(ui).iter().map(move |(id, label)| MenuItem {
                plugin: plugin.clone(),
                title: display_name(plugin),
                id: id.clone(),
                label: label.clone(),
            })
        })
        .collect()
}

/// What plugins put in the status bar, empty ones left out, as one line.
pub fn status_bar_text() -> String {
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    reg.plugins
        .values()
        .filter(|ui| !ui.status_bar.is_empty())
        .map(|ui| ui.status_bar.as_str())
        .collect::<Vec<_>>()
        .join("  \u{b7}  ")
}

/// One plugin's section on the details panel.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct DetailsSection {
    pub plugin: String,
    pub title: String,
    /// Empty until the plugin has answered for this torrent.
    pub rows: Vec<(String, String)>,
}

/// Every plugin's section on the details panel, for one torrent.
pub fn details_sections(hash: &str) -> Vec<DetailsSection> {
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    reg.plugins
        .iter()
        .filter(|(_, ui)| !ui.details_title.is_empty())
        .map(|(plugin, ui)| DetailsSection {
            plugin: plugin.clone(),
            title: ui.details_title.clone(),
            rows: if ui.details_hash == hash { ui.details_rows.clone() } else { Vec::new() },
        })
        .collect()
}

/// The plugins' column in the torrent list, if any plugin declared one:
/// its caption and each torrent's text.
///
/// One column, however many plugins: with one, it carries that plugin's
/// caption; with several, `None` for the caption - the front end names it -
/// and each torrent's texts joined in plugin-name order.
pub fn column() -> Option<(Option<String>, BTreeMap<String, String>)> {
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let declared: Vec<&PluginUi> = reg.plugins.values().filter(|ui| !ui.column_title.is_empty()).collect();
    match declared.as_slice() {
        [] => None,
        [one] => Some((Some(one.column_title.clone()), one.column_values.clone())),
        many => {
            let mut values: BTreeMap<String, String> = BTreeMap::new();
            for ui in many {
                for (hash, text) in &ui.column_values {
                    let cell = values.entry(hash.clone()).or_default();
                    if !cell.is_empty() {
                        cell.push_str(" \u{b7} ");
                    }
                    cell.push_str(text);
                }
            }
            Some((None, values))
        }
    }
}

/// Ask every plugin with a details section to fill it in for this torrent.
pub fn request_details(hash: &str, origin: Origin) {
    let wanting: Vec<String> = {
        let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        reg.plugins
            .iter()
            .filter(|(_, ui)| !ui.details_title.is_empty())
            .map(|(plugin, _)| plugin.clone())
            .collect()
    };
    for plugin in wanting {
        post_from(origin, UiEvent::Details { plugin, hash: hash.to_owned() });
    }
}

/// The items in one plugin's dropdown, as `(id, label)`.
pub fn menu_items(plugin: &str) -> Vec<(String, String)> {
    REGISTRY
        .lock()
        .ok()
        .and_then(|reg| reg.plugins.get(plugin).map(|ui| ui.menu_items.clone()))
        .unwrap_or_default()
}

/// Whether this plugin asked for a Configure button.
pub fn configurable(plugin: &str) -> bool {
    REGISTRY
        .lock()
        .is_ok_and(|reg| reg.plugins.get(plugin).is_some_and(|ui| ui.configurable))
}

/// Post a click back to the plugin that drew the thing clicked.
///
/// Dropped on the floor when the host is not running: a window left on screen
/// after plugins were switched off should be inert, not a panic.
pub fn post(event: UiEvent) {
    post_from(Origin::Desktop, event);
}

/// The same, naming where the click came from.
pub fn post_from(origin: Origin, event: UiEvent) {
    let sink = REGISTRY.lock().ok().and_then(|reg| reg.events.clone());
    if let Some(sink) = sink {
        sink(origin, event);
    }
}

/// Say why a handler did not finish, in the plugin's own window.
///
/// The log has it too, but a window stuck on "Checking..." with a healthy log
/// file somewhere else is indistinguishable from the plugin having hung. The
/// status line is where someone is already looking.
pub fn report_failure(plugin: &str, func: &str, err: &str) {
    let message = format!("{func} failed: {err}");
    update(plugin, move |ui| {
        if ui.has_window() {
            ui.status = message;
        }
    });
}

/// Forget every plugin's surfaces, keeping the channels open.
///
/// For a reload: the set about to be loaded declares its own, and a menu
/// belonging to a plugin that has just been switched off must not linger in
/// the bar. Repaints, or the removed titles would stay on screen until
/// something else happened to ask for one.
pub fn clear_surfaces() {
    if let Ok(mut reg) = REGISTRY.lock() {
        reg.plugins.clear();
    }
    request_repaint();
}

/// Forget everything. Called when the host stops so a stale menu does not
/// outlive the plugin that put it there.
pub fn clear() {
    clear_surfaces();
    if let Ok(mut reg) = REGISTRY.lock() {
        reg.events = None;
    }
}

#[cfg(test)]
mod tests {
    /// A plugin's name is a file stem, so it is however the author spelled it.
    /// Only the first letter is ours to change.
    #[test]
    fn a_plugin_is_named_for_a_menu_without_being_rewritten() {
        assert_eq!(display_name("player"), "Player");
        assert_eq!(display_name("rss"), "Rss");
        assert_eq!(display_name("My-Tool"), "My-Tool", "already capitalised");
        assert_eq!(display_name("my-tool"), "My-tool", "the rest is left alone");
        assert_eq!(display_name(""), "");
        // Not every script HAS an upper case, and a name in one must come back
        // whole rather than empty.
        assert_eq!(display_name("\u{4e2d}\u{6587}"), "\u{4e2d}\u{6587}");
        // One lower-case letter can become two upper-case ones, which is why
        // this cannot be a single-byte swap.
        assert_eq!(display_name("\u{df}tool"), "SStool");
    }

    use super::*;

    // The registry is process-wide and the test harness is threaded, so these
    // use names of their own and never call `clear()` - one test wiping the
    // registry out from under another is a flaky failure that says nothing
    // about the code.

    fn item(id: &str, label: &str) -> (String, String) {
        (String::from(id), String::from(label))
    }

    /// The bar shows the declared title, and falls back to the plugin's own
    /// name rather than a blank dropdown when it has not set one.
    #[test]
    fn a_menu_without_a_title_is_listed_by_its_plugin_name() {
        let _hosts = super::super::testing::shared();
        update("menu-titled", |ui| {
            ui.menu_title = String::from("Feeds");
            ui.menu_items = vec![item("go", "Open")];
        });
        update("menu-untitled", |ui| {
            ui.menu_items = vec![item("go", "Open")];
        });

        let listed: Vec<(String, String)> = menus()
            .into_iter()
            .filter(|(name, _)| name.starts_with("menu-"))
            .collect();
        assert_eq!(
            listed,
            vec![
                (String::from("menu-titled"), String::from("Feeds")),
                (String::from("menu-untitled"), String::from("menu-untitled")),
            ]
        );
    }

    /// Declaring a title is not declaring a menu. Without items there is
    /// nothing to open, so the bar must not grow a dead dropdown.
    #[test]
    fn a_menu_with_no_items_is_not_listed() {
        let _hosts = super::super::testing::shared();
        update("empty-menu", |ui| ui.menu_title = String::from("Nothing"));
        assert!(!menus().iter().any(|(name, _)| name == "empty-menu"));

        update("empty-menu", |ui| ui.menu_items = vec![item("a", "A")]);
        assert!(menus().iter().any(|(name, _)| name == "empty-menu"));
    }

    /// One dropdown per plugin, and that is structural: a plugin holds a
    /// single title and a single item list, so declaring a menu twice replaces
    /// it. There is no arrangement of calls that puts two titles in the bar.
    #[test]
    fn declaring_a_menu_twice_replaces_it() {
        let _hosts = super::super::testing::shared();
        update("twice", |ui| {
            ui.menu_title = String::from("First");
            ui.menu_items = vec![item("a", "A")];
        });
        update("twice", |ui| {
            ui.menu_title = String::from("Second");
            ui.menu_items = vec![item("b", "B"), item("c", "C")];
        });

        let mine: Vec<(String, String)> = menus()
            .into_iter()
            .filter(|(name, _)| name == "twice")
            .collect();
        assert_eq!(
            mine,
            vec![(String::from("twice"), String::from("Second"))],
            "a plugin must occupy exactly one place in the menu bar"
        );
        assert_eq!(menu_items("twice").len(), 2);
    }

    /// `windows()` is what the web API lists, so it must show exactly the
    /// plugins that have declared a window - not every plugin that has ever
    /// touched its surface. A plugin with only a menu, or only a status line,
    /// has nothing for the browser to draw.
    #[test]
    fn only_plugins_with_a_window_are_listed() {
        let _hosts = super::super::testing::shared();
        update("web-has-window", |ui| {
            ui.title = String::from("Has one");
            ui.configurable = true;
            ui.icon = String::from("M 0 0 L 16 16 Z");
        });
        update("web-no-window", |ui| ui.status = String::from("no window here"));

        let listed = windows();
        let found = |name: &str| listed.iter().any(|w| w.name == name);

        assert!(found("web-has-window"), "a declared window was not listed");
        assert!(!found("web-no-window"), "a plugin with no window was listed");

        let info = listed
            .iter()
            .find(|w| w.name == "web-has-window")
            .cloned()
            .expect("just asserted it is there");
        assert_eq!(info.title, "Has one");
        // The icon travels with the rest: the front ends read it from here, so
        // a window listed without it would draw the fallback initial forever.
        assert_eq!(info.icon, "M 0 0 L 16 16 Z");
    }

    /// One plugin's surfaces are not another's, and the snapshot is a copy -
    /// the UI thread must never hold a reference into the registry to draw.
    #[test]
    fn surfaces_are_per_plugin() {
        let _hosts = super::super::testing::shared();
        update("iso-a", |ui| ui.status = String::from("first"));
        update("iso-b", |ui| {
            ui.status = String::from("second");
            ui.configurable = true;
        });

        assert_eq!(snapshot("iso-a").unwrap().status, "first");
        assert_eq!(snapshot("iso-b").unwrap().status, "second");
        assert!(snapshot("iso-never-seen").is_none());

        assert!(configurable("iso-b"));
        assert!(!configurable("iso-a"), "configurable must be opted into");
        assert!(!configurable("iso-never-seen"));
    }

    /// A browser opening a plugin's window must not open one on the desktop.
    ///
    /// The shipped plugins call `ui_show()` from `on_ui_menu` and
    /// `on_ui_configure`, and those handlers run for a web click exactly as
    /// they do for a local one. Without the origin, clicking Open in a browser
    /// put a window on whoever's screen was running the session.
    ///
    /// Not parallel-safe with the other tests in this file if they shared the
    /// presenter, which is why this one installs its own and asserts on a
    /// counter it alone owns.
    #[test]
    fn a_web_click_does_not_open_a_window_on_the_desktop() {
        let _hosts = super::super::testing::shared();
        use std::sync::atomic::{AtomicUsize, Ordering};

        static OPENED: AtomicUsize = AtomicUsize::new(0);
        set_presenter(|| {}, |_| {
            OPENED.fetch_add(1, Ordering::SeqCst);
        });

        // The default, and what a click in the desktop window means.
        with_origin(Origin::Desktop, || show("origin-test"));
        assert_eq!(OPENED.load(Ordering::SeqCst), 1, "a local click opens it");

        with_origin(Origin::Web, || show("origin-test"));
        assert_eq!(
            OPENED.load(Ordering::SeqCst),
            1,
            "a web click must not reach the desktop presenter"
        );

        // And the origin does not leak past the handler it belonged to.
        show("origin-test");
        assert_eq!(OPENED.load(Ordering::SeqCst), 2, "origin outlived its event");
    }

    /// A plugin has a window once it has named one, or while a form of its is
    /// up, and not otherwise - which is what `ui_show` and the menu both key
    /// off.
    #[test]
    fn a_window_exists_only_once_it_is_named() {
        let _hosts = super::super::testing::shared();
        update("win-none", |ui| ui.rows.push(Row::default()));
        assert!(!snapshot("win-none").unwrap().has_window());

        update("win-named", |ui| ui.title = String::from("Feeds"));
        assert!(snapshot("win-named").unwrap().has_window());

        update("win-form", |ui| ui.form_id = String::from("settings"));
        assert!(snapshot("win-form").unwrap().has_window(), "its form is its window");
        update("win-form", |ui| ui.form_id.clear());
        assert!(!snapshot("win-form").unwrap().has_window(), "and goes with it");
    }

    /// The `kind`s the web page sends, spelled as it spells them, and nothing
    /// else: an event the window could not raise must not parse.
    #[test]
    fn the_browser_can_send_exactly_the_events_the_window_can_raise() {
        let parse = |json: &str| serde_json::from_str::<UiEvent>(json);
        for kind in ["opened", "configure"] {
            assert!(parse(&format!(r#"{{"kind":"{kind}","plugin":"p"}}"#)).is_ok(), "{kind}");
        }
        assert!(matches!(
            parse(r#"{"kind":"torrentmenu","plugin":"p","id":"x","hashes":["a","b"]}"#),
            Ok(UiEvent::TorrentMenu { hashes, .. }) if hashes.len() == 2
        ));
        assert!(parse(r#"{"kind":"details","plugin":"p","hash":"h"}"#).is_ok());
        assert!(matches!(
            parse(r#"{"kind":"formconfigure","plugin":"p","id":"f","field":"x","values":[["x","1"]]}"#),
            Ok(UiEvent::FormConfigure { field, values, .. }) if field == "x" && values.len() == 1
        ));
        for kind in ["row", "group", "button", "menu", "form", "formcancel"] {
            assert!(parse(&format!(r#"{{"kind":"{kind}","plugin":"p","id":"x"}}"#)).is_ok(), "{kind}");
        }
        assert!(matches!(
            parse(r#"{"kind":"filemenu","plugin":"p","id":"x","hash":"h","index":2}"#),
            Ok(UiEvent::FileMenu { index: 2, .. })
        ));
        for bad in ["formcancelled", "FormCancelled", "Row", "anything"] {
            assert!(parse(&format!(r#"{{"kind":"{bad}","plugin":"p","id":"x"}}"#)).is_err(), "{bad}");
        }
    }
}
