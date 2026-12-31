// The Slint half of plugin windows.
//
// `crate::plugins::ui` holds the state and knows nothing about Slint; this
// draws it and sends the clicks back. The two are joined by two closures
// installed once at startup, both of which hop to the event loop - the plugin
// host is on its own thread and must never touch a component directly.
//
// Windows live in a thread-local rather than on `Ui`, because the closures
// handed to the host have to be `Send` and `Ui` is an `Rc`. Everything in here
// runs on the UI thread, which is what makes that safe.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use super::{L, MainWindow, PluginButton, PluginField, PluginRowItem, PluginWindow};
use crate::plugins::ui;

/// `open-menu` in app.slint: 0 none, 1 File, 2 View, 3 Help, 4 a plugin's own.
const PLUGIN_MENU: i32 = 4;

thread_local! {
    /// Plugin name to its window, for as long as that window is open. A
    /// closed one is dropped on the next open - see `open`.
    static OPEN: RefCell<HashMap<String, PluginWindow>> = RefCell::new(HashMap::new());

    /// The main window, for the menu bar. Held here rather than threaded
    /// through every caller: Preferences reaches plugins too, and it has no
    /// reason to know about MainWindow in order to do that.
    static MAIN: RefCell<Option<slint::Weak<MainWindow>>> = const { RefCell::new(None) };

    /// How to translate a key for the windows this module creates.
    ///
    /// Slint globals are per top-level component, so a plugin window gets its
    /// own `L` and it starts unwired - every `L.s(...)` in it then returns the
    /// empty string. `wire_translations` in mod.rs is the fix everywhere else;
    /// it needs the `Ui`, which does not exist yet when `install` runs, so the
    /// lookup arrives separately through `set_translator`.
    static TRANSLATE: RefCell<Option<Lookup>> = const { RefCell::new(None) };
}

/// A key to its translation, for the windows this module creates.
pub type Lookup = Rc<dyn Fn(&str) -> SharedString>;

/// Teach this module how to translate. Called once the `Ui` exists.
pub fn set_translator(lookup: Lookup) {
    TRANSLATE.with(|slot| *slot.borrow_mut() = Some(lookup));
    // Any window already open re-reads its captions. There are none at
    // startup, but changing language calls this again.
    OPEN.with(|open| open.borrow().values().for_each(super::bump_translations));
}

/// Teach the plugin host how to reach the UI. Called once, after the main
/// window exists and before the host is spawned.
pub fn install(main: &MainWindow) {
    MAIN.with(|slot| *slot.borrow_mut() = Some(main.as_weak()));

    ui::set_presenter(
        || {
            // Ignored: a failure here means the event loop is gone, which is
            // shutdown, and a plugin repainting into it is not a problem.
            let _ = slint::invoke_from_event_loop(refresh);
        },
        |name| {
            let _ = slint::invoke_from_event_loop(move || open(&name));
        },
    );

    // Catch up on anything already declared. The plugin host is started before
    // the window exists, so a plugin that calls `ui_menu` from
    // `on_session_start` did so when there was no presenter to notify - and
    // without this its dropdown would not appear until it next touched the
    // UI, which for a plugin that only polls is a minute away.
    refresh();
}

/// Re-read every open window's state, and rebuild the menu bar's plugin
/// dropdowns.
fn refresh() {
    if let Some(window) = main_window() {
        let titles: Vec<SharedString> = ui::menus()
            .into_iter()
            .map(|(_, title)| SharedString::from(title))
            .collect();
        // A dropdown that is open while its plugin's menu disappears would be
        // showing items nothing will answer, so close it.
        if window.get_open_menu() == PLUGIN_MENU
            && usize::try_from(window.get_open_plugin()).is_ok_and(|i| i >= titles.len())
        {
            window.set_open_menu(0);
        }
        window.set_plugin_menu_titles(ModelRc::new(VecModel::from(titles)));
    }

    OPEN.with(|open| {
        for (name, window) in open.borrow().iter() {
            if let Some(state) = ui::snapshot(name) {
                // A window that was only ever its form goes with the form,
                // rather than staying up empty.
                if !state.has_window() && window.get_form_id() != "" {
                    let _ = window.hide();
                }
                apply(window, &state);
            }
        }
    });
}

/// For the screenshots: a plugin's window, if it is open.
#[cfg(test)]
pub fn opened(name: &str) -> Option<PluginWindow> {
    OPEN.with(|open| open.borrow().get(name).map(|w| w.clone_strong()))
}

/// Open a plugin's window, or raise it if it is already up.
pub fn open(name: &str) {
    // A plugin can declare a menu, or ask to be configurable, without ever
    // declaring a window - so having an entry here is not the same as having
    // something to show, and an unnamed window would come up blank.
    let Some(state) = ui::snapshot(name).filter(|ui| ui.has_window()) else {
        tracing::debug!("plugin {name} has no window to open");
        return;
    };

    // A window that is no longer on screen was closed, and its entry is only
    // still here because nothing had reason to look. Reusing it would re-show
    // the same window: no fade-in, and whatever the last open left in it. Every
    // closed one goes, not just this plugin's, since this is the only moment
    // that sweeps the map.
    //
    // Taken out of the map and dropped only once it is no longer borrowed, so
    // nothing a window runs as it is destroyed can find the map locked.
    let closed: Vec<(String, PluginWindow)> = OPEN.with(|open| {
        open.borrow_mut()
            .extract_if(|_, window| !window.window().is_visible())
            .collect()
    });
    drop(closed);

    // Built outside the borrow: `make` wires callbacks, and a callback firing
    // while the map is mutably borrowed would panic.
    let fresh = OPEN.with(|open| !open.borrow().contains_key(name));
    if fresh {
        let Some(window) = make(name) else { return };
        OPEN.with(|open| {
            open.borrow_mut().insert(name.to_owned(), window);
        });
    }

    let shown = OPEN.with(|open| {
        let open = open.borrow();
        let Some(window) = open.get(name) else {
            return false;
        };
        apply(window, &state);
        if let Err(err) = window.show() {
            tracing::error!("cannot show the window for plugin {name}: {err}");
            return false;
        }
        // Raise it: choosing it a second time should bring the window
        // forward, not silently do nothing because it is already up.
        window.window().set_minimized(false);
        // Same treatment every other window gets.
        super::modal::theme_title_bar(window, super::modal::remembered_theme());
        super::clamp_to_screen(window);
        true
    });

    if shown {
        // `fresh` and not merely `shown`: raising a window that is already up
        // is not an opening, and telling the plugin otherwise is a trap it
        // cannot get out of. A plugin that calls `ui_show()` from its own
        // `on_ui_open` - which reads like the obvious way to write "open my
        // settings" - would be shown, told it was opened, ask to be shown
        // again, and so on for ever; closing the window just means the next
        // turn of the loop builds a new one.
        //
        // The sweep above leaves only visible windows in the map, so `fresh`
        // is exactly "this window is about to appear".
        if fresh {
            // The plugin's chance to fill the window before it is looked at.
            ui::post(ui::UiEvent::Opened {
                plugin: name.to_owned(),
            });
        }
        refresh();
    }
}

/// Fill the dropdown for the plugin title at this position in the bar.
///
/// Called as the menu opens rather than kept in step continuously: only one
/// dropdown is open at a time, so there is no reason to hold every plugin's
/// items in the UI at once.
pub fn fill_menu(index: i32) {
    let menus = ui::menus();
    let items = usize::try_from(index)
        .ok()
        .and_then(|i| menus.get(i))
        .map(|(plugin, _)| ui::menu_items(plugin))
        .unwrap_or_default();

    if let Some(window) = main_window() {
        window.set_plugin_menu_items(buttons(&items));
    }
}

/// A plugin menu item was chosen. Addressed to whichever plugin's dropdown is
/// open, which is the one the bar last filled.
pub fn activate_menu(id: &str) {
    let Some(window) = main_window() else { return };
    let menus = ui::menus();
    let Some((plugin, _)) = usize::try_from(window.get_open_plugin())
        .ok()
        .and_then(|i| menus.get(i))
    else {
        return;
    };
    ui::post(ui::UiEvent::Menu {
        plugin: plugin.clone(),
        id: id.to_owned(),
    });
}

fn make(name: &str) -> Option<PluginWindow> {
    let window = match PluginWindow::new() {
        Ok(window) => window,
        Err(err) => {
            tracing::error!("cannot create a window for plugin {name}: {err}");
            return None;
        }
    };

    {
        // The window's own `L`. Without this every caption drawn by the markup
        // - the empty-list message, and the form's Save and Cancel - comes out
        // blank, which reads as a theming fault rather than a missing string.
        let lookup = TRANSLATE.with(|slot| slot.borrow().clone());
        window.global::<L>().on_s(move |_revision, key| match &lookup {
            Some(lookup) => lookup(key.as_str()),
            None => SharedString::new(),
        });
    }

    {
        let plugin = name.to_owned();
        window.on_row_activated(move |id| {
            ui::post(ui::UiEvent::Row {
                plugin: plugin.clone(),
                id: id.to_string(),
            });
        });
    }

    {
        let plugin = name.to_owned();
        window.on_group_activated(move |id| {
            ui::post(ui::UiEvent::Group {
                plugin: plugin.clone(),
                id: id.to_string(),
            });
        });
    }

    {
        let plugin = name.to_owned();
        window.on_button_pressed(move |id, input| {
            ui::post(ui::UiEvent::Button {
                plugin: plugin.clone(),
                id: id.to_string(),
                input: input.to_string(),
            });
        });
    }

    {
        // Save reads the model back rather than tracking every keystroke: the
        // controls write into `fields` as they are edited, so the model IS the
        // filled-in form by the time this runs.
        let plugin = name.to_owned();
        let weak = window.as_weak();
        window.on_form_saved(move || {
            let Some(window) = weak.upgrade() else { return };
            let values: Vec<(String, String)> = window
                .get_fields()
                .iter()
                .map(|f| (f.id.to_string(), f.value.to_string()))
                .collect();
            let id = window.get_form_id().to_string();
            ui::post(ui::UiEvent::Form {
                plugin: plugin.clone(),
                id,
                values,
            });
        });
    }

    {
        // Browse, for a `file` field. The dialog runs here rather than being
        // sent to the plugin as an event, for two reasons: a native file
        // dialog has to be opened from the UI thread, and the value belongs in
        // the form the user is still filling in - posting it to the plugin
        // would mean a round trip that redraws the form and throws away
        // everything else typed into it.
        //
        // The chosen path is written straight into the model, which is what
        // Save reads back, so it needs no separate bookkeeping.
        let weak = window.as_weak();
        window.on_pick_form_file(move |field_id, label| {
            let Some(window) = weak.upgrade() else { return };
            let Some(path) = super::ask(rfd::FileDialog::new().set_title(label.to_string()), |p| p.pick_file())
            else {
                return;
            };
            let fields = window.get_fields();
            for i in 0..fields.row_count() {
                let Some(mut f) = fields.row_data(i) else { continue };
                if f.id == field_id {
                    f.value = path.to_string_lossy().as_ref().into();
                    fields.set_row_data(i, f);
                    break;
                }
            }
        });
    }

    {
        // Cancel is the plugin's business, not the window's: it is the plugin
        // that knows what to put back on screen. Its own event rather than a
        // save with no values, which would be indistinguishable from a form
        // somebody emptied on purpose.
        // The gear after a checkbox: the form as it stands goes with it, the
        // same reading Save does, so the plugin can put it back as it was.
        let plugin = name.to_owned();
        let weak = window.as_weak();
        window.on_form_configure(move |field| {
            let Some(window) = weak.upgrade() else { return };
            let values: Vec<(String, String)> = window
                .get_fields()
                .iter()
                .map(|f| (f.id.to_string(), f.value.to_string()))
                .collect();
            ui::post(ui::UiEvent::FormConfigure {
                plugin: plugin.clone(),
                id: window.get_form_id().to_string(),
                field: field.to_string(),
                values,
            });
        });
    }

    {
        let plugin = name.to_owned();
        let weak = window.as_weak();
        window.on_form_cancelled(move || {
            let Some(window) = weak.upgrade() else { return };
            ui::post(ui::UiEvent::FormCancelled {
                plugin: plugin.clone(),
                id: window.get_form_id().to_string(),
            });
        });
    }

    {
        // Hidden, not dropped - the same reason every other dialog here is
        // kept: dropping a window from inside its own callback is trouble.
        let (plugin, weak) = (name.to_owned(), window.as_weak());
        window.on_closed(move || {
            if let Some(window) = weak.upgrade() {
                cancel_form(&plugin, &window);
                let _ = window.hide();
            }
        });
        // The title bar's close as well as Escape.
        let (plugin, weak) = (name.to_owned(), window.as_weak());
        window.window().on_close_requested(move || {
            if let Some(window) = weak.upgrade() {
                cancel_form(&plugin, &window);
            }
            slint::CloseRequestResponse::HideWindow
        });
    }

    Some(window)
}

/// Closing a window with a form up is Cancel: otherwise the plugin still
/// thinks the form is open - and a plugin whose only window is its form would
/// keep one, with an Open button in Preferences leading back into it.
fn cancel_form(plugin: &str, window: &PluginWindow) {
    if window.get_form_id() != "" {
        ui::post(ui::UiEvent::FormCancelled {
            plugin: plugin.to_owned(),
            id: window.get_form_id().to_string(),
        });
    }
}

fn apply(window: &PluginWindow, state: &ui::PluginUi) {
    // A plugin with only a form names no window: the form's title is it.
    let title = if state.title.is_empty() { &state.form_title } else { &state.title };
    window.set_window_title(SharedString::from(title));
    window.set_status(SharedString::from(&state.status));
    window.set_placeholder(SharedString::from(&state.placeholder));

    window.set_buttons(buttons(&state.buttons));

    window.set_rows(rows_of(&state.rows));
    window.set_groups(rows_of(&state.groups));

    // Only when the form actually changed. Re-pushing the model on every
    // refresh would throw away whatever had been typed into it - the plugin
    // redraws its lists on a timer, and the form is edited in place.
    let same_form = window.get_form_id() == state.form_id.as_str();
    let same_fields = window
        .get_fields()
        .iter()
        .map(|f| f.id)
        .eq(state.fields.iter().map(|f| SharedString::from(&f.id)));
    if !same_form || !same_fields {
        window.set_form_id(SharedString::from(&state.form_id));
        window.set_form_title(SharedString::from(&state.form_title));
        window.set_fields(fields_of(&state.fields));
    }
}

/// The main window, while there is one.
fn main_window() -> Option<MainWindow> {
    MAIN.with(|slot| slot.borrow().as_ref().and_then(slint::Weak::upgrade))
}

/// `(id, label)` pairs - a window's buttons, a menu's items - as the markup
/// takes them.
fn buttons(pairs: &[(String, String)]) -> ModelRc<PluginButton> {
    let buttons: Vec<PluginButton> = pairs
        .iter()
        .map(|(id, label)| PluginButton {
            id: SharedString::from(id),
            label: SharedString::from(label),
        })
        .collect();
    ModelRc::new(VecModel::from(buttons))
}

fn fields_of(fields: &[ui::Field]) -> ModelRc<PluginField> {
    let fields: Vec<PluginField> = fields
        .iter()
        .map(|f| PluginField {
            id: SharedString::from(&f.id),
            label: SharedString::from(&f.label),
            kind: SharedString::from(&f.kind),
            value: SharedString::from(&f.value),
            options: ModelRc::new(VecModel::from(
                f.options
                    .iter()
                    .map(SharedString::from)
                    .collect::<Vec<_>>(),
            )),
            hint: SharedString::from(&f.hint),
            configure: f.configure,
        })
        .collect();
    ModelRc::new(VecModel::from(fields))
}

fn rows_of(rows: &[ui::Row]) -> ModelRc<PluginRowItem> {
    let rows: Vec<PluginRowItem> = rows
        .iter()
        .map(|row| PluginRowItem {
            id: SharedString::from(&row.id),
            title: SharedString::from(&row.title),
            subtitle: SharedString::from(&row.subtitle),
            selected: row.selected,
        })
        .collect();
    ModelRc::new(VecModel::from(rows))
}

