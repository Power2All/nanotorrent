// The Search window's Rust half: start a search on the plugins' engines, read
// the results back while they arrive, and hand the chosen one over.
//
// Held in a thread-local like the plugin windows, and for the same reason:
// everything here runs on the UI thread, and the window outlives the click
// that opened it.

use std::cell::RefCell;
use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::{SearchHitRow, SearchWindow, Ui, ui_string};
use crate::core::utils;
use crate::plugins::search::{self, CATEGORIES, Engine, Hit};

/// How often a running search is read back.
const POLL: std::time::Duration = std::time::Duration::from_millis(300);

struct State {
    window: SearchWindow,
    ui: Rc<Ui>,
    /// The engines as the dropdown lists them, after "All engines".
    engines: Vec<Engine>,
    id: Option<u64>,
    /// What the list shows, in the order it shows it - row indices from the
    /// window index into this.
    hits: Vec<Hit>,
    /// Column and ascending; `None` keeps the order results arrived in.
    sort: Option<(i32, bool)>,
    timer: slint::Timer,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Open the Search window, or raise it.
pub(super) fn open(ui: &Rc<Ui>) {
    let exists = STATE.with(|s| s.borrow().is_some());
    if !exists {
        let Some(window) = make(ui) else { return };
        STATE.with(|s| {
            *s.borrow_mut() = Some(State {
                window,
                ui: ui.clone(),
                engines: Vec::new(),
                id: None,
                hits: Vec::new(),
                sort: None,
                timer: slint::Timer::default(),
            });
        });
    }
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(state) = s.as_mut() else { return };
        fill_choices(state);
        let window = &state.window;
        if let Err(err) = window.show() {
            tracing::error!("cannot show the search window: {err}");
            return;
        }
        window.window().set_minimized(false);
        super::modal::theme_title_bar(window, super::modal::remembered_theme());
        super::clamp_to_screen(window);
    });
}

/// Category and engine names, in the language now in use. Re-read on every
/// open: engines come and go with their plugins.
fn fill_choices(state: &mut State) {
    let tr = state.ui.tr.borrow();
    let categories: Vec<SharedString> =
        CATEGORIES.iter().map(|c| ui_string(&tr, &format!("search_cat_{c}"))).collect();
    state.engines = search::engines();
    let engines: Vec<SharedString> = std::iter::once(ui_string(&tr, "search_all_engines"))
        .chain(state.engines.iter().map(|e| SharedString::from(e.title.as_str())))
        .collect();
    let w = &state.window;
    w.set_categories(ModelRc::new(VecModel::from(categories)));
    w.set_engines(ModelRc::new(VecModel::from(engines)));
    if w.get_engine() as usize > state.engines.len() {
        w.set_engine(0);
    }
}

fn make(ui: &Rc<Ui>) -> Option<SearchWindow> {
    let window = SearchWindow::new()
        .map_err(|err| tracing::error!("cannot create the search window: {err}"))
        .ok()?;
    super::wire_translations(&window, ui);

    window.on_search(|| with(start));
    window.on_stop(|| {
        with(|state| {
            if let Some(id) = state.id {
                search::stop(id);
            }
            poll(state);
        })
    });
    window.on_sort(|column| {
        with(|state| {
            // -1 is a double-click: the order the results arrived in, which
            // the search itself still holds.
            if column < 0 {
                state.sort = None;
                if let Some(search) = state.id.and_then(search::get) {
                    state.hits = search.results;
                }
                show(state);
                return;
            }
            state.sort = match state.sort {
                Some((c, ascending)) if c == column => Some((c, !ascending)),
                // Most seeds first is what anyone sorting by seeds wants, and
                // newest first by date.
                _ => Some((column, !matches!(column, 1..=3 | 5))),
            };
            show(state);
        })
    });
    window.on_download(|row| {
        with(|state| {
            let Some(hit) = state.hits.get(row as usize) else { return };
            let tr = state.ui.tr.borrow();
            let text = if search::download(&hit.engine, &hit.link) {
                tr.i18n_args("search_downloading", &[&hit.name])
            } else {
                tr.i18n("search_no_host")
            };
            drop(tr);
            state.window.set_status(text.into());
        })
    });
    window.on_open_page(|row| {
        with(|state| {
            // The plugin's link, so only a web page: a file path or any other
            // scheme handed to the desktop could start a program.
            if let Some(hit) = state.hits.get(row as usize).filter(|h| is_web_page(&h.desc_link)) {
                utils::open_target(&hit.desc_link);
            }
        })
    });
    Some(window)
}

fn with(f: impl FnOnce(&mut State)) {
    STATE.with(|s| {
        if let Some(state) = s.borrow_mut().as_mut() {
            f(state);
        }
    });
}

fn is_web_page(link: &str) -> bool {
    let lower = link.trim().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}

fn start(state: &mut State) {
    let w = &state.window;
    let category = CATEGORIES.get(w.get_category() as usize).copied().unwrap_or("all");
    let engines: Vec<String> = match (w.get_engine() as usize).checked_sub(1) {
        Some(i) => state.engines.get(i).map(|e| vec![e.id.clone()]).unwrap_or_default(),
        None => Vec::new(),
    };
    if let Some(id) = state.id {
        search::stop(id);
    }
    state.hits.clear();
    state.id = search::start(&w.get_query(), category, &engines);
    w.set_selected(-1);
    if state.id.is_none() {
        let text = state.ui.tr.borrow().i18n("search_no_engine");
        w.set_status(text.into());
        w.set_running(false);
        show(state);
        return;
    }
    w.set_running(true);
    state.timer.start(slint::TimerMode::Repeated, POLL, || with(poll));
    poll(state);
}

fn poll(state: &mut State) {
    let Some(search) = state.id.and_then(search::get) else {
        state.timer.stop();
        state.window.set_running(false);
        return;
    };
    let running = search.running();
    // Only when something arrived: rebuilding the model moves nobody's
    // selection, but it does repaint the whole list.
    if search.results.len() != state.hits.len() {
        state.hits = search.results;
        show(state);
    }
    let tr = state.ui.tr.borrow();
    let mut status = tr.i18n_args("search_results", &[&state.hits.len().to_string()]);
    if running {
        status = format!("{status} - {}", tr.i18n("searching"));
    }
    drop(tr);
    state.window.set_status(status.into());
    state.window.set_running(running);
    if !running {
        state.timer.stop();
    }
}

fn show(state: &mut State) {
    if let Some((column, ascending)) = state.sort {
        state.hits.sort_by(|a, b| {
            let ord = match column {
                1 => a.size.cmp(&b.size),
                2 => a.seeds.cmp(&b.seeds),
                3 => a.leechers.cmp(&b.leechers),
                4 => a.engine_title.to_lowercase().cmp(&b.engine_title.to_lowercase()),
                5 => a.pub_date.cmp(&b.pub_date),
                _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            };
            if ascending { ord } else { ord.reverse() }
        });
    }
    let count = |n: i64| if n < 0 { SharedString::from("-") } else { n.to_string().into() };
    let rows: Vec<SearchHitRow> = state
        .hits
        .iter()
        .map(|h| SearchHitRow {
            name: h.name.as_str().into(),
            size: if h.size < 0 { "-".into() } else { utils::to_human_file_size(h.size).into() },
            seeds: count(h.seeds),
            leechers: count(h.leechers),
            published: published_text(h.pub_date).into(),
            engine: h.engine_title.as_str().into(),
            has_page: is_web_page(&h.desc_link),
        })
        .collect();
    state.window.set_rows(ModelRc::new(VecModel::from(rows)));
}

/// For the screenshots: the open window showing these results, as a search
/// would have left them.
#[cfg(test)]
pub(super) fn show_hits(hits: Vec<Hit>) -> Option<SearchWindow> {
    with(|state| {
        state.hits = hits;
        show(state);
    });
    STATE.with(|s| s.borrow().as_ref().map(|state| state.window.clone_strong()))
}

/// When the site says a result was published, as a local date; "-" when it
/// did not say.
fn published_text(secs: i64) -> String {
    chrono::DateTime::from_timestamp(secs, 0)
        .filter(|_| secs > 0)
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| String::from("-"))
}

/// The language changed: re-read every caption, and the dropdowns built here.
pub(super) fn retranslate() {
    with(|state| {
        super::bump_translations(&state.window);
        fill_choices(state);
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_web_pages_are_opened() {
        assert!(super::is_web_page("https://example.org/t/1"));
        assert!(super::is_web_page(" HTTP://example.org"));
        assert!(!super::is_web_page("file:///etc/passwd"));
        assert!(!super::is_web_page("C:\\Windows\\notepad.exe"));
        assert!(!super::is_web_page("javascript:alert(1)"));
        assert!(!super::is_web_page(""));
    }

    #[test]
    fn a_publication_date_is_a_local_day_or_a_dash() {
        // 2025-10-09 08:53 UTC: the 8th or the 9th, by time zone.
        let day = super::published_text(1_760_000_000);
        assert!(day == "2025-10-09" || day == "2025-10-08", "{day}");
        for unknown in [0, -1, i64::MAX] {
            assert_eq!(super::published_text(unknown), "-");
        }
    }
}
