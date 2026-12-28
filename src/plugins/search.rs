//! Search engines that plugins provide, and the searches run through them.
//!
//! A plugin with the `search` permission calls `search_engine(title,
//! categories)` once and defines `on_search(query, category)`; inside that
//! handler it fetches and parses whatever site it knows and hands rows back
//! with `search_results(rows)`. The window (desktop or web) only ever talks
//! to this registry: it starts a search, reads its results back while the
//! plugins fill it in, and can stop it.
//!
//! The work itself happens on the plugin thread, one engine after another -
//! the same thread every other handler runs on, so a script never has to
//! think about two of its handlers running at once.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use serde::Serialize;

/// The categories an engine may say it searches, as qBittorrent names them:
/// a plugin written with those in mind needs no mapping. "all" is always
/// there.
pub const CATEGORIES: [&str; 9] = ["all", "anime", "books", "games", "movies", "music", "pictures", "software", "tv"];

/// Results kept per search. Enough for any page of results a site serves;
/// a script stuck in a loop stops adding past it.
const RESULTS_MAX: usize = 5_000;

/// Searches kept to be read back. A window reads its own as it runs and
/// never goes back more than one, so a few is plenty.
const SEARCHES_KEPT: usize = 8;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Engine {
    pub plugin: String,
    pub title: String,
    pub categories: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Hit {
    /// The plugin it came from - where a download is sent.
    pub engine: String,
    pub engine_title: String,
    pub name: String,
    /// A magnet link or a URL the .torrent is fetched from.
    pub link: String,
    /// Bytes, or -1 when the site did not say.
    pub size: i64,
    pub seeds: i64,
    pub leechers: i64,
    /// The page about it on the site, if there is one.
    pub desc_link: String,
    /// Seconds since 1970, or 0 when not known.
    pub pub_date: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Search {
    pub id: u64,
    pub query: String,
    pub category: String,
    /// Engines still to run or running, by plugin name.
    pub pending: Vec<String>,
    pub results: Vec<Hit>,
    pub stopped: bool,
}

impl Search {
    pub fn running(&self) -> bool {
        !self.stopped && !self.pending.is_empty()
    }
}

/// What the plugin thread is asked to do.
pub enum Job {
    Run(u64),
    /// A result was chosen: `engine` gets `on_search_download(link)` if it
    /// has one, and otherwise the link is added the ordinary way.
    Download { engine: String, link: String },
}

struct Registry {
    engines: BTreeMap<String, Engine>,
    searches: VecDeque<Search>,
    next_id: u64,
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    engines: BTreeMap::new(),
    searches: VecDeque::new(),
    next_id: 1,
});

type Sink = Box<dyn Fn(Job) + Send>;
static SINK: Mutex<Option<Sink>> = Mutex::new(None);

thread_local! {
    /// The search and engine the plugin thread is running right now, so
    /// `search_results` knows where rows go without a script passing an id.
    static CURRENT: std::cell::RefCell<Option<(u64, String)>> = const { std::cell::RefCell::new(None) };
}

fn registry() -> std::sync::MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where jobs go: the plugin host, while it runs.
pub(super) fn set_sink(sink: Option<Sink>) {
    *SINK.lock().unwrap_or_else(|e| e.into_inner()) = sink;
}

fn send(job: Job) -> bool {
    match SINK.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some(sink) => {
            sink(job);
            true
        }
        None => false,
    }
}

/// Every engine the running plugins provide, by plugin name.
pub fn engines() -> Vec<Engine> {
    registry().engines.values().cloned().collect()
}

pub(super) fn register(plugin: &str, title: String, categories: Vec<String>) {
    let mut categories: Vec<String> = categories
        .into_iter()
        .map(|c| c.trim().to_ascii_lowercase())
        .filter(|c| CATEGORIES.contains(&c.as_str()) && c != "all")
        .collect();
    categories.dedup();
    categories.insert(0, String::from("all"));
    registry().engines.insert(plugin.to_owned(), Engine { plugin: plugin.to_owned(), title, categories });
}

/// Forget every engine - the host is reloading or stopping, and whichever
/// plugins come back will register theirs again. Searches still running are
/// ended: nothing is left to finish them.
pub(super) fn clear() {
    let mut reg = registry();
    reg.engines.clear();
    for search in reg.searches.iter_mut() {
        search.pending.clear();
    }
}

/// Start a search on `engines` (every engine when empty) and hand back its
/// id. `None` when there is no engine to ask, or no host to ask it.
pub fn start(query: &str, category: &str, engines: &[String]) -> Option<u64> {
    let query = query.trim();
    if query.is_empty() {
        return None;
    }
    let category = if CATEGORIES.contains(&category) { category } else { "all" };
    let id = {
        let mut reg = registry();
        let pending: Vec<String> = reg
            .engines
            .values()
            .filter(|e| engines.is_empty() || engines.contains(&e.plugin))
            .filter(|e| e.categories.iter().any(|c| c == category))
            .map(|e| e.plugin.clone())
            .collect();
        if pending.is_empty() {
            return None;
        }
        let id = reg.next_id;
        reg.next_id += 1;
        reg.searches.push_back(Search {
            id,
            query: query.to_owned(),
            category: category.to_owned(),
            pending,
            results: Vec::new(),
            stopped: false,
        });
        while reg.searches.len() > SEARCHES_KEPT {
            reg.searches.pop_front();
        }
        id
    };
    if send(Job::Run(id)) {
        Some(id)
    } else {
        stop(id);
        None
    }
}

/// A search as it stands - results so far, and whether more may come.
pub fn get(id: u64) -> Option<Search> {
    registry().searches.iter().find(|s| s.id == id).cloned()
}

/// Stop a search. An engine in the middle of its handler finishes it, but
/// `search_results` tells it to stop, and no further engine is started.
pub fn stop(id: u64) {
    if let Some(search) = registry().searches.iter_mut().find(|s| s.id == id) {
        search.stopped = true;
        search.pending.clear();
    }
}

/// Hand a chosen result to the engine it came from. False when there is no
/// plugin host to take it.
pub fn download(engine: &str, link: &str) -> bool {
    !link.trim().is_empty() && send(Job::Download { engine: engine.to_owned(), link: link.trim().to_owned() })
}

/// The query and category to run `engine` with, if the search still wants it.
pub(super) fn next_for(id: u64) -> Option<(String, String, String)> {
    let reg = registry();
    let search = reg.searches.iter().find(|s| s.id == id)?;
    if search.stopped {
        return None;
    }
    let engine = search.pending.first()?.clone();
    Some((engine, search.query.clone(), search.category.clone()))
}

/// `engine` has finished with search `id`, whatever it did.
pub(super) fn finished(id: u64, engine: &str) {
    if let Some(search) = registry().searches.iter_mut().find(|s| s.id == id) {
        search.pending.retain(|e| e != engine);
    }
}

/// Run `f` as engine `engine` working on search `id`.
pub(super) fn as_current<T>(id: u64, engine: &str, f: impl FnOnce() -> T) -> T {
    CURRENT.with(|c| *c.borrow_mut() = Some((id, engine.to_owned())));
    let out = f();
    CURRENT.with(|c| *c.borrow_mut() = None);
    out
}

/// Add rows to the search the calling plugin is running. False when it is not
/// running one, or the search was stopped - the script's cue to stop
/// fetching pages.
pub(super) fn add_results(plugin: &str, hits: Vec<Hit>) -> bool {
    let Some((id, engine)) = CURRENT.with(|c| c.borrow().clone()) else {
        return false;
    };
    if engine != plugin {
        return false;
    }
    let mut reg = registry();
    let title = reg.engines.get(plugin).map(|e| e.title.clone()).unwrap_or_else(|| plugin.to_owned());
    let Some(search) = reg.searches.iter_mut().find(|s| s.id == id) else {
        return false;
    };
    if search.stopped {
        return false;
    }
    let room = RESULTS_MAX.saturating_sub(search.results.len());
    search.results.extend(hits.into_iter().take(room).map(|mut h| {
        h.engine = plugin.to_owned();
        h.engine_title = title.clone();
        h
    }));
    true
}

/// A size as sites write it: a number of bytes, or "1.4 GiB", "700 MB",
/// "12,3 KB". -1 when it cannot be read.
pub fn parse_size(text: &str) -> i64 {
    let text = text.trim().replace(',', ".");
    let split = text.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let Ok(number) = number.trim().replace(' ', "").parse::<f64>() else {
        return -1;
    };
    let unit = unit.trim().to_ascii_lowercase();
    let power = match unit.trim_end_matches("ib").trim_end_matches('b') {
        "" => 0,
        "k" => 1,
        "m" => 2,
        "g" => 3,
        "t" => 4,
        "p" => 5,
        _ => return -1,
    };
    // Sites write "MB" and mean MiB as often as not; 1024 is what qBittorrent's
    // engines assume too.
    let bytes = number * 1024f64.powi(power);
    if bytes.is_finite() && bytes >= 0.0 { bytes as i64 } else { -1 }
}

/// A search on one engine, without a plugin host behind it: the test calls
/// the engine itself.
#[cfg(test)]
pub(super) fn begin(query: &str, engine: &str) -> u64 {
    let mut reg = registry();
    let id = reg.next_id;
    reg.next_id += 1;
    reg.searches.push_back(Search {
        id,
        query: query.to_owned(),
        category: String::from("all"),
        pending: vec![engine.to_owned()],
        results: Vec::new(),
        stopped: false,
    });
    id
}

#[cfg(test)]
pub(super) fn unregister(plugin: &str) {
    registry().engines.remove(plugin);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_as_sites_write_them() {
        assert_eq!(parse_size("1024"), 1024);
        assert_eq!(parse_size("1 KiB"), 1024);
        assert_eq!(parse_size("1.5 MB"), 1_572_864);
        assert_eq!(parse_size("2,5 GB"), 2_684_354_560);
        assert_eq!(parse_size("700MiB"), 734_003_200);
        assert_eq!(parse_size("?"), -1);
        assert_eq!(parse_size("12 parsecs"), -1);
        assert_eq!(parse_size(""), -1);
    }

    /// With no plugin host to run it, a search is not left looking busy: it
    /// is refused and recorded as stopped, and so is a download. Only the
    /// newest few searches are kept to read back. And rows reach a search
    /// only from the engine running it, and only while it is still there.
    #[test]
    fn a_search_needs_its_host_and_its_engine() {
        // Alone: no host may be running, and the searches evicted below may
        // not be anyone else's.
        let _hosts = super::super::testing::exclusive();
        register("search-nohost", String::from("No host"), vec![String::from("Movies")]);
        assert_eq!(engines().iter().find(|e| e.plugin == "search-nohost").unwrap().categories, ["all", "movies"]);
        let first = begin("kept?", "search-nohost");
        assert_eq!(start("query", "movies", &[String::from("search-nohost")]), None);
        assert!(!download("search-nohost", "magnet:?xt=urn:btih:00"), "nothing to take it");

        for _ in 0..SEARCHES_KEPT {
            start("query", "all", &[]);
        }
        assert_eq!(get(first), None, "an old search outlived the eight after it");
        let refused = registry().searches.back().cloned().unwrap();
        assert!(refused.stopped && !refused.running(), "a search nobody will run is stopped");

        let id = begin("rows", "search-nohost");
        let hit = || vec![Hit { name: String::from("x"), link: String::from("magnet:?x"), ..Default::default() }];
        assert!(!add_results("search-nohost", hit()), "not inside an engine's handler");
        assert!(!as_current(id, "search-nohost", || add_results("someone-else", hit())), "from another plugin");
        assert!(!as_current(u64::MAX, "search-nohost", || add_results("search-nohost", hit())), "into a search that is gone");
        assert!(as_current(id, "search-nohost", || add_results("search-nohost", hit())));
        assert_eq!(get(id).unwrap().results[0].engine_title, "No host");
        unregister("search-nohost");
    }
}
