// Port of src/picotorrent/bittorrent/session.{hpp,cpp} and
// torrenthandle.{hpp,cpp}.
//
// The original wrapped Rasterbar-libtorrent; this port wraps librqbit, a
// pure-Rust BitTorrent engine. The session reads its settings from the same
// SQLite configuration the C++ version used (libtorrent.* keys, the
// listen_interface table and rate limit settings) and persists torrent
// metadata (labels, added/completed timestamps, queue position) in the same
// `torrent` table. Fast-resume state is handled by librqbit's JSON session
// persistence instead of the torrent_resume_data table.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;

use crate::bittorrent::metainfo;
use chrono::{DateTime, Local};
use librqbit::limits::LimitsConfig;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, Api, ManagedTorrent,
    Session as RqbitSession, SessionOptions, SessionPersistenceConfig, TorrentStatsState,
    generate_azereus_style,
};

use crate::core::configuration::Configuration;
use crate::core::database::Database;
use crate::core::environment::Environment;

use super::torrentstatus::{State, TorrentStatus};

/// Parameters for adding a torrent - port of addparams.hpp.
#[derive(Clone, Default)]
pub struct AddParams {
    pub save_path: Option<String>,
    pub start_torrent: bool,
    pub only_files: Option<Vec<usize>>,
    pub label_id: Option<i32>,
    /// Goes in at queue position 0 instead of at the end.
    pub top_of_queue: bool,
    /// When a started add stops by itself. Ignored when `start_torrent` is off.
    pub stop_condition: StopCondition,
    /// File priorities picked before adding, by file index: anything but
    /// Normal, which is the default and stored by not storing it. Skipped files
    /// belong here as well as out of `only_files` - the Files tab reads the
    /// table, and a priority changed later rebuilds `only_files` from it.
    pub file_priorities: HashMap<usize, i64>,
}

/// qBittorrent's "stop condition" for an add that is started. Serialized as
/// qBittorrent spells it, which is also what the web interface sends.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug, serde::Deserialize)]
pub enum StopCondition {
    #[default]
    None,
    /// Stopped as soon as the file list is known: a magnet fetches its
    /// metadata and goes no further. A .torrent already has it, so it goes
    /// in stopped.
    MetadataReceived,
    /// Whatever is already on disk is checked, then it stops.
    FilesChecked,
}

/// What to bring across from a PicoTorrent install.
#[derive(Clone, Copy, Default, Debug)]
pub struct ImportOptions {
    /// Remove every torrent already in this session first. The files are left
    /// alone either way.
    pub purge: bool,
    /// Copy the settings this build also has.
    pub settings: bool,
    /// Add every torrent paused (issue #55), rather than starting the whole
    /// list - and checking all of it - at once.
    pub paused: bool,
}

/// What an import actually did, so it can be reported rather than guessed at.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct ImportReport {
    pub imported: usize,
    /// Already in this session, so left alone.
    pub skipped: usize,
    /// Did not make it: a row with neither metadata nor a magnet to rebuild
    /// it from, or one the engine refused outright. A failure that happens
    /// inside the engine's own task after it accepted the torrent is not
    /// counted here - it arrives as an error event instead.
    pub failed: usize,
    /// Torrents removed again because the migration was cancelled or failed.
    /// Non-zero only on a run that did not finish.
    pub reverted: usize,
    /// True when the run stopped early and was rolled back.
    pub cancelled: bool,
    /// Settings copied across. Zero when the option was off.
    pub settings: usize,
}

/// Per-torrent metadata persisted in the `torrent` table. A new one is
/// `added_on`, `label_id` and `queue_position` with the rest `Default`: not
/// completed, nothing uploaded.
#[derive(Clone, Default)]
struct TorrentMeta {
    added_on: DateTime<Local>,
    completed_on: Option<DateTime<Local>>,
    label_id: Option<i32>,
    queue_position: i64,
    /// Bytes this torrent has ever uploaded, across every session.
    ///
    /// Kept here and in the `torrent` table rather than read from the engine,
    /// because the engine's figure counts only the current session: rebuilding
    /// it - which `apply_settings` does for ANY preference change - starts it
    /// again at zero, and the ratio along with it.
    uploaded_total: i64,
    /// The engine's own counter as of the last tick, so the delta can be taken.
    ///
    /// Session-local: a fresh process, or a rebuilt engine, starts at zero and
    /// the first tick treats the whole live figure as new. That is what makes
    /// the total survive the rebuild rather than double-counting it.
    seen_uploaded: i64,
    /// `uploaded_total` as last written to the database, so a tick only writes
    /// when there is something worth writing.
    flushed_uploaded: i64,
    /// The v1/v2 info hashes, computed once from the info dict.
    ///
    /// Cached because `list()` runs on the one-second UI tick and hashing is
    /// proportional to the info dictionary, which for a torrent with many
    /// files runs to hundreds of kilobytes - re-hashing every torrent every
    /// second would be pure waste. `None` means "not computed yet", which is
    /// also the state a magnet sits in until its metadata arrives.
    info_hashes: Option<(Option<String>, Option<String>)>,
    /// What the user renamed it to, shown instead of the metadata's name.
    display_name: Option<String>,
    /// Made by the stats poll for a torrent the engine had before
    /// `on_torrent_added` recorded it - an add still in flight, where the
    /// engine answers before the spawned task does. That entry knows nothing
    /// of the add's label or queue place, so the add's own record replaces it
    /// instead of deferring to it.
    placeholder: bool,
}

/// Not downloaded at all.
pub const PRIORITY_SKIP: i64 = 0;
/// The default, and the level a file with no stored row is at.
pub const PRIORITY_NORMAL: i64 = 1;
pub const PRIORITY_HIGH: i64 = 2;
pub const PRIORITY_MAX: i64 = 3;

/// Fold one tick's engine counter into a running upload total.
///
/// Returns the new total and the watermark to remember. The engine counts only
/// the session it is currently running, so the figure goes BACKWARDS whenever
/// that session is rebuilt - which `apply_settings` does for any preference
/// change at all - or the torrent is re-added. When it does, the live number is
/// the new session's whole contribution rather than a continuation of the old
/// one, and subtracting the stale watermark would yield a negative delta and
/// walk the total down.
fn accumulate_uploaded(total: i64, seen: i64, live: i64) -> (i64, i64) {
    let delta = if live >= seen { live - seen } else { live };
    (total + delta, live)
}

/// Fold every torrent's live upload counter into its total, then write each
/// total that changed.
///
/// Folding first is the point. A total only moves when something folds the
/// engine's counter into it, and that used to happen only in `torrents()`, so
/// writing "every total" before a rebuild or on exit wrote whatever the last
/// list refresh had seen - and lost the rest when the engine went.
fn flush_uploads(
    rq: &RqbitSession,
    meta: &Mutex<HashMap<String, TorrentMeta>>,
    db: &Database,
) {
    let live: Vec<(String, i64)> = rq.with_torrents(|torrents| {
        torrents
            .map(|(_, h)| (h.info_hash().as_string(), h.stats().uploaded_bytes as i64))
            .collect()
    });
    let pending: Vec<(String, i64)> = {
        let mut meta = meta.lock().unwrap();
        for (hash, live) in live {
            if let Some(m) = meta.get_mut(&hash) {
                (m.uploaded_total, m.seen_uploaded) =
                    accumulate_uploaded(m.uploaded_total, m.seen_uploaded, live);
            }
        }
        meta.iter_mut()
            .filter(|(_, m)| m.uploaded_total != m.flushed_uploaded)
            .map(|(hash, m)| {
                m.flushed_uploaded = m.uploaded_total;
                (hash.clone(), m.uploaded_total)
            })
            .collect()
    };
    write_uploads(db, &pending);
}

/// Write a batch of upload totals in one transaction.
///
/// `with` hands out a shared reference, hence `unchecked_transaction`
/// (rolled back on drop if anything fails). The batch is what matters: one
/// commit instead of an fsync per torrent.
fn write_uploads(db: &Database, rows: &[(String, i64)]) {
    if rows.is_empty() {
        return;
    }
    let _ = db.with(|conn| {
        let tx = conn.unchecked_transaction()?;
        let mut stmt = tx.prepare("update torrent set uploaded_bytes = ?1 where info_hash = ?2")?;
        for (hash, uploaded) in rows {
            stmt.execute(rusqlite::params![uploaded, hash])?;
        }
        drop(stmt);
        tx.commit()
    });
}

/// What the share-limit guard measures a torrent by: its ratio, and when it
/// completed.
///
/// The ratio is over the all-time upload total, the same figure the ratio
/// column shows - not the engine's counter, which covers only the current
/// session and so restarts at zero on every launch and every settings change.
/// The live counter is folded in here, by both `torrents()` and the share-limit
/// guard - a headless build may never call the former; the watermark makes folding twice safe.
fn share_reading(
    meta: Option<&mut TorrentMeta>,
    live_uploaded: i64,
    progress_bytes: u64,
) -> (f64, Option<DateTime<Local>>) {
    let (uploaded, completed_on) = match meta {
        Some(m) => {
            (m.uploaded_total, m.seen_uploaded) =
                accumulate_uploaded(m.uploaded_total, m.seen_uploaded, live_uploaded);
            (m.uploaded_total, m.completed_on)
        }
        None => (live_uploaded, None),
    };
    let ratio = match progress_bytes {
        0 => 0.0,
        downloaded => uploaded as f64 / downloaded as f64,
    };
    (ratio, completed_on)
}

/// File indices in the order the engine should ask for them, most wanted first.
///
/// Highest priority first, and within a level the original file order, so a
/// torrent where nothing has been prioritised comes out exactly as it went in.
/// Skipped files are still on the list: they have been taken out of
/// `only_files` already, and leaving them off here would only mean the engine
/// filling the gap itself.
///
/// Stable rather than sorted by name: upstream sorts by filename because many
/// torrents have a random file order, but once someone has said which files
/// matter, second-guessing the rest of the order is not this function's job.
fn priority_order(count: usize, stored: &HashMap<usize, i64>) -> Vec<usize> {
    let mut order: Vec<usize> = (0..count).collect();
    let level = |i: &usize| stored.get(i).copied().unwrap_or(PRIORITY_NORMAL);
    // Descending by level; `sort_by_key` is stable, so equal levels keep the
    // file order they came in with.
    order.sort_by_key(|i| std::cmp::Reverse(level(i)));
    order
}

/// A torrent the engine forgets only to add it straight back - a recheck, a
/// move, a tracker edit, a folder rename - marked so for as long as this
/// lives. The scan does not call it removed meanwhile, and so not added either
/// once it is back: that toasted "Added" and told every plugin the torrent had
/// gone and come back, whenever a tick fell in between.
struct Readding(Arc<Mutex<std::collections::HashSet<String>>>, String);

impl Readding {
    fn new(set: &Arc<Mutex<std::collections::HashSet<String>>>, hash: String) -> Self {
        set.lock().unwrap().insert(hash.clone());
        Readding(set.clone(), hash)
    }
}

impl Drop for Readding {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}

/// Which torrents have just gone live, so the file ordering can follow them.
///
/// The engine builds a fresh live state every time a torrent starts - resumed
/// by hand or by the queue, re-added, restored at startup, carried into a
/// rebuilt session - and whatever was handed to the old state is gone with it.
/// Keyed on that state's identity rather than on "paused last tick", so a
/// pause and resume between two ticks, which is what a reannounce is, still
/// counts as a start.
///
/// Generic only so the test can stand in a plain `Arc` for the engine's state.
struct LiveStarts<T>(HashMap<String, std::sync::Weak<T>>);

impl<T> Default for LiveStarts<T> {
    fn default() -> Self {
        LiveStarts(HashMap::new())
    }
}

impl<T> LiveStarts<T> {
    /// True the first time this live state is seen for `hash`; `None` is a
    /// torrent that is not live. The `Weak` held for the last one keeps its
    /// allocation, so a new state can never reuse the address and pass for it.
    fn started(&mut self, hash: &str, live: Option<&Arc<T>>) -> bool {
        let Some(live) = live else {
            self.0.remove(hash);
            return false;
        };
        if self.0.get(hash).is_some_and(|last| std::ptr::eq(last.as_ptr(), Arc::as_ptr(live))) {
            return false;
        }
        self.0.insert(hash.to_string(), Arc::downgrade(live));
        true
    }
}

/// Where row `at` ends up, in a queue of `len` rows.
///
/// Split out because this is the arithmetic worth checking: every one of these
/// is an off-by-one waiting to happen, and none of them is visible from a test
/// that has to stand a real session up first.
///
/// Moving saturates rather than wrapping - "down" from the last row stays put
/// instead of jumping to the top, which is what every list in every application
/// does and what anyone holding the key down expects.
fn queue_target(at: usize, len: usize, to: QueueMove) -> usize {
    let last = len.saturating_sub(1);
    match to {
        QueueMove::Top => 0,
        QueueMove::Bottom => last,
        QueueMove::Up => at.saturating_sub(1),
        QueueMove::Down => (at + 1).min(last),
    }
}

/// Where a torrent should go in the queue.
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueueMove {
    Top,
    Up,
    Down,
    Bottom,
}

/// An open read over one file of a torrent. See [`Session::stream_file`].
pub struct FileStreamOpen {
    /// The file's own name, for `Content-Disposition`.
    pub name: String,
    /// The whole file's length, for `Content-Range`.
    pub file_len: u64,
    /// First and last byte this stream will produce, inclusive.
    pub start: u64,
    pub end: u64,
    /// Byte chunks in order. Dropping this ends the reader.
    pub chunks: tokio::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
}

pub struct FileEntry {
    /// The file's index in the torrent - what priorities and `only_files` key
    /// by. Not its position in [`Session::files`], which leaves padding files
    /// out unless they are shown.
    pub index: usize,
    pub name: String,
    pub length: u64,
    pub included: bool,
    pub progress: f32,
}

/// Result of resolving a magnet's metadata (see `Session::resolve_magnet`).
///
/// Both carry the uri exactly as it was handed in, which is how the Add dialog
/// knows which of its rows the answer belongs to.
pub enum MagnetOutcome {
    /// Reconstructed .torrent bytes, ready to feed the add-torrent dialog.
    Resolved { uri: String, bytes: Vec<u8> },
    /// Resolution failed. The magnet can still be added - it then keeps
    /// looking from the transfer list, which is where it can be seen.
    Failed { uri: String },
}

/// A magnet the user has added whose metadata has not arrived yet.
///
/// librqbit only puts a magnet in its session once the info dictionary is in
/// hand, and until then there is no handle - so without this the torrent is
/// nowhere: not in the list, not removable, and lost on restart. qBittorrent
/// shows such a torrent as "Downloading metadata", and this is what lets that
/// row exist here too. The `torrent` and `torrent_magnet_uri` rows are written
/// when it is accepted, so it survives a restart and keeps its queue slot.
struct PendingMagnet {
    /// As the user gave it; normalised again on every attempt.
    uri: String,
    /// The `dn=` of the link, or the info hash when it has none.
    name: String,
    params: AddParams,
    /// The fetch in flight. `None` while stopped, or after it gave up.
    task: Option<tokio::task::AbortHandle>,
    /// Why the last attempt gave up; empty while it is still trying.
    error: String,
}

impl PendingMagnet {
    /// Not yet fetching, and nothing gone wrong yet.
    fn new(uri: String, hash: &str, params: AddParams) -> Self {
        let name = magnet_display_name(&uri).unwrap_or_else(|| hash.to_owned());
        PendingMagnet { uri, name, params, task: None, error: String::new() }
    }
}

/// What a background magnet fetch needs to finish adding the torrent, cloned
/// into the task because the task outlives any borrow of the session.
#[derive(Clone)]
struct MagnetFetch {
    rt: tokio::runtime::Handle,
    inner: Arc<std::sync::RwLock<Arc<RqbitSession>>>,
    db: Arc<Database>,
    meta: Arc<Mutex<HashMap<String, TorrentMeta>>>,
    events: EventBus,
    pending: Arc<Mutex<HashMap<String, PendingMagnet>>>,
}

/// The identity a magnet will have in the engine, as lowercase hex: the v1
/// hash, or for a v2-only link its truncated v2 hash - the same choice
/// [`crate::bittorrent::v2::normalise_magnet`] makes. `None` for a link naming
/// no hash this can read.
fn magnet_wire_hash(uri: &str) -> Option<String> {
    Some(crate::bittorrent::v2::magnet_hashes(uri).wire_id()?.as_string())
}

/// The `dn=` parameter of a magnet, percent- and plus-decoded.
fn magnet_display_name(uri: &str) -> Option<String> {
    let query = uri.strip_prefix("magnet:?")?;
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| key == "dn")
        .map(|(_, name)| name.into_owned())
        .filter(|name| !name.trim().is_empty())
}

/// The magnets [`MagnetFetch::save`] recorded, and whether each was fetching.
fn read_pending_magnets(db: &Arc<Database>) -> Vec<(String, bool)> {
    let value = Configuration::new(db.clone()).get_persistent("session.pending_magnets");
    parse_pending_magnets(value.as_deref().unwrap_or_default())
}

/// `hash:1,hash:0` - split out so the format is tested without a database.
fn parse_pending_magnets(value: &str) -> Vec<(String, bool)> {
    value
        .split(',')
        .filter_map(|item| {
            let (hash, running) = item.split_once(':')?;
            (!hash.is_empty()).then(|| (hash.to_string(), running != "0"))
        })
        .collect()
}

/// What to call a magnet before its metadata says: its `dn=`, else its hash,
/// else the link itself.
pub fn magnet_label(uri: &str) -> String {
    magnet_display_name(uri)
        .or_else(|| magnet_wire_hash(uri))
        .unwrap_or_else(|| uri.to_string())
}

/// The engine options every FRESH add starts from, `.torrent` or magnet.
fn fresh_add_options(db: &Arc<Database>, params: &AddParams) -> AddTorrentOptions {
    let stop = if params.start_torrent { params.stop_condition } else { StopCondition::None };
    AddTorrentOptions {
        paused: !params.start_torrent || stop != StopCondition::None,
        // Engine patch 0026: check the data, stay paused.
        verify_paused: stop == StopCondition::FilesChecked,
        output_folder: incomplete_folder(&Configuration::new(db.clone()), params),
        // A fresh add names a DESTINATION, so the containing-directory
        // rule applies to it: one file lands in the folder as itself,
        // several land in a directory named after the torrent. Only here -
        // every other add in this file is a RE-add, pointing at data that
        // is already somewhere, and must use the folder verbatim.
        output_folder_subfolder: true,
        only_files: params.only_files.clone(),
        overwrite: true,
        ..Default::default()
    }
}

/// The engine options for adding a magnet, rebuilt for every attempt because
/// the v2 interceptor collects state and must not be shared between two.
///
/// `uri` is the link as given, not [`crate::bittorrent::v2::normalise_magnet`]'s
/// rewrite: that drops the `btmh`, after which a v2-only link reads as a v1
/// one and got the engine's SHA-1 metadata check - "info checksum invalid" -
/// instead of the SHA-256 one, and a hybrid link lost its v2 identity.
fn magnet_add_options(
    db: &Arc<Database>,
    uri: &str,
    params: &AddParams,
) -> AddTorrentOptions {
    let mut opts = fresh_add_options(db, params);
    // Promotes a hybrid magnet's v1 hash into `xt` where the engine will find
    // it, and turns a v2-only link into a message rather than "didn't contain a
    // BTv1 infohash".
    let hashes = crate::bittorrent::v2::magnet_hashes(uri);
    if hashes.v1.is_some()
        && let Some(v2) = hashes.v2
    {
        // A hybrid magnet names both; announce under both.
        opts.secondary_info_hash = Some(librqbit::Id20::new(*v2.first_chunk().unwrap()));
    } else if hashes.is_v2_only() {
        // v2-only. The info dict arrives over BEP 9, but the piece hashes do
        // not - they come from the peer over the BEP 52 hash exchange. One
        // object does all of it and then becomes the torrent's piece verifier,
        // so the layers it collected are exactly what pieces are checked
        // against.
        tracing::info!("resolving a v2-only magnet");
        let magnet = Arc::new(crate::bittorrent::v2::V2Magnet::default());
        opts.metadata_interceptor = Some(magnet.clone());
        opts.piece_verifier = Some(magnet.clone());
        // And it serves them, once verified - to the next peer resolving the
        // same magnet. After a restart the stored .torrent carries them.
        opts.hash_provider = Some(magnet);
    }
    opts
}

impl MagnetFetch {
    /// Start (or restart) fetching one pending magnet on the current engine.
    ///
    /// The engine's own add does the waiting: it asks DHT and the trackers for
    /// peers, takes the info dictionary from the first that has it, and only
    /// then creates the torrent. There is no timeout - a magnet nobody is
    /// seeding right now may well be seeded tomorrow, and the row says what it
    /// is doing in the meantime.
    fn spawn(&self, hash: &str) {
        let (uri, params) = {
            let mut pending = self.pending.lock().unwrap();
            let Some(entry) = pending.get_mut(hash) else { return };
            if let Some(task) = entry.task.take() {
                task.abort();
            }
            entry.error.clear();
            (entry.uri.clone(), entry.params.clone())
        };

        let fixed = crate::bittorrent::v2::normalise_magnet(&uri);

        let this = self.clone();
        let key = hash.to_string();
        // Held across the spawn, so a fetch that fails at once cannot record
        // its failure before its own handle is stored - which would then
        // overwrite it and leave the row looking busy forever.
        let mut pending = self.pending.lock().unwrap();
        let opts = magnet_add_options(&self.db, &uri, &params);
        let task = self.rt.spawn(async move {
            let rq = this.inner.read().unwrap().clone();
            let result = rq.add_torrent(AddTorrent::from_url(fixed), Some(opts)).await;
            let handle = match result {
                Ok(AddTorrentResponse::Added(_, handle))
                | Ok(AddTorrentResponse::AlreadyManaged(_, handle)) => handle,
                Ok(AddTorrentResponse::ListOnly(_)) => return,
                Err(err) => {
                    this.give_up(&key, format!("{err:#}"));
                    return;
                }
            };
            // Removed while its metadata was on the way in: the engine has
            // just been handed a torrent nobody wants any more.
            let removed = this.pending.lock().unwrap().remove(&key).is_none();
            if removed {
                let id = librqbit::api::TorrentIdOrHash::Id(handle.id());
                let _ = rq.delete(id, false).await;
                return;
            }
            this.save();
            tracing::info!("magnet metadata arrived: {}", handle.name().unwrap_or_default());
            // The rows were written when it was accepted; this refreshes the
            // stored link and fills in anything a crash in between lost.
            Session::on_torrent_added(
                &this.db,
                &this.meta,
                &handle.info_hash().as_string(),
                &AddTorrentSource::MagnetUri(uri),
                &params,
            );
        });

        match pending.get_mut(hash) {
            Some(entry) => entry.task = Some(task.abort_handle()),
            // Removed between the two locks.
            None => task.abort(),
        }
        drop(pending);
        self.save();
    }

    /// Remember which magnets are waiting, and whether each was fetching, so a
    /// restart brings them back.
    ///
    /// A list of its own rather than "every `torrent_magnet_uri` row the engine
    /// has no torrent for": that would also re-add, at a guessed save path,
    /// every magnet-added torrent whose engine state was lost - which
    /// [`quarantine_unreadable_session_index`] deliberately does not do.
    fn save(&self) {
        let value = self
            .pending
            .lock()
            .unwrap()
            .iter()
            // One that gave up is tried again after a restart - it is likely
            // to have been the network, not the link.
            .map(|(hash, e)| {
                let running = e.task.is_some() || !e.error.is_empty();
                format!("{hash}:{}", u8::from(running))
            })
            .collect::<Vec<_>>()
            .join(",");
        Configuration::new(self.db.clone()).set_persistent("session.pending_magnets", &value);
    }

    /// Leave the row in the list, stopped, with the reason on it - removing it
    /// would lose what the user asked for, and Resume tries again.
    fn give_up(&self, hash: &str, reason: String) {
        if let Some(entry) = self.pending.lock().unwrap().get_mut(hash) {
            entry.task = None;
            entry.error = reason.clone();
        }
        self.save();
        report_error(
            &self.events,
            SessionError::new("error_add_torrent_failed", [reason]),
        );
    }

    /// Stop every fetch in flight and say which they were, so they can be
    /// started again on a rebuilt engine. Stopped first rather than left to
    /// fail: a fetch whose session is torn down under it gives up with an
    /// error, which would leave the row stopped and pop a message about what
    /// was only a settings change.
    fn suspend_running(&self) -> Vec<String> {
        let mut pending = self.pending.lock().unwrap();
        pending
            .iter_mut()
            .filter_map(|(hash, entry)| {
                entry.task.take().map(|task| {
                    task.abort();
                    hash.clone()
                })
            })
            .collect()
    }
}

/// Serialised for `GET /api/torrents/{hash}/trackers` as "source", "tier" or
/// "tracker".
#[derive(PartialEq, Default, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackerRowKind {
    /// A peer-discovery source pseudo-row (DHT / LSD / PeX).
    Source,
    /// A "Tier #N" group header.
    Tier,
    /// A real tracker URL.
    #[default]
    Tracker,
}

/// The two layers the Overview's pieces bar draws, one entry per column.
///
/// Both vectors are the same length. A piece cannot be held and in flight at
/// once - the engine reserves it, then marks it held - so per PIECE they are
/// disjoint. Per COLUMN both can be non-zero, once there are more pieces than
/// pixels and one column covers a run containing some of each.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct PieceMap {
    /// How much of each column is downloaded and verified.
    pub have: Vec<u8>,
    /// How much of it is being requested from a peer right now.
    pub inflight: Vec<u8>,
}

/// One row of the Trackers tab, and of `GET /api/torrents/{hash}/trackers`.
#[derive(Default, serde::Serialize)]
pub struct TrackerRow {
    pub kind: TrackerRowKind,
    /// Text for the URL column (tracker rows are indented).
    pub label: String,
    pub status: String,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    pub fails: u32,
    #[serde(skip)]
    pub next_announce: Option<std::time::SystemTime>,
}

impl TrackerRow {
    /// A discovery-source row, with its live (seeds, leeches).
    ///
    /// `None` leaves the columns empty rather than showing zeros: nothing is
    /// connected through this source right now, which is not the same claim as
    /// "this source found a swarm with no seeds in it".
    fn source(label: &str, status: String, counts: Option<(u32, u32)>) -> Self {
        let (seeders, leechers) = counts.unzip();
        TrackerRow {
            kind: TrackerRowKind::Source,
            label: label.to_string(),
            status,
            seeders,
            leechers,
            ..Default::default()
        }
    }

    /// A tier heading row in the Trackers tab - a label with no statistics of
    /// its own, grouping the trackers announced together.
    fn tier(label: String) -> Self {
        TrackerRow {
            kind: TrackerRowKind::Tier,
            label,
            ..Default::default()
        }
    }
}

/// One peer, for the Peers tab, `GET /api/torrents/{hash}/peers` and the
/// plugin `peers()`.
#[derive(serde::Serialize)]
pub struct PeerEntry {
    pub addr: String,
    pub state: String,
    pub fetched_bytes: u64,
    pub pieces: u32,
    /// Bytes sent to this peer.
    pub uploaded_bytes: u64,
    /// `"tcp"`, `"utp"` or `"socks"`; empty while still connecting.
    pub connection: String,
    /// What the peer calls itself in its extended handshake (`v`), empty if
    /// it has not said.
    pub client: String,
    /// How much of the torrent the peer has, 0 to 1, from the pieces it has
    /// announced; 0 until it has.
    pub progress: f32,
}

/// Something that happened to a torrent, delivered to every subscriber.
///
/// Lifecycle is derived by diffing the live torrent set against the previous
/// tick rather than hooked into each add/remove call site, so a torrent added
/// by the UI, the web API, IPC or a plugin all raise the same event through
/// one path.
#[derive(Clone, Debug)]
pub enum SessionEvent {
    TorrentAdded { hash: String, name: String },
    /// Asked to add a torrent the session already holds.
    ///
    /// Not an error - re-adding is harmless and the torrent is there either
    /// way - but it is not an add, and reporting it as one made a batch of
    /// three look like it had added one.
    TorrentDuplicate { hash: String, name: String },
    TorrentCompleted { hash: String, name: String },
    TorrentRemoved { hash: String, name: String },
    /// Background work failed where there was no caller to return it to.
    Error(SessionError),
}

/// A background failure, as a translation key and its arguments.
///
/// Deliberately not a finished sentence. These are raised down here, where
/// there is no translator, and displayed by two front ends that each have one;
/// formatting at the raise site is how English used to end up in the middle of
/// a German window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionError {
    /// A key in `lang/*.json`, or `None` when the text is already final - an
    /// error from further down with no wording of ours around it.
    pub key: Option<&'static str>,
    /// `{0}`, `{1}`, ... for that key; the whole message when `key` is `None`.
    pub args: Vec<String>,
}

impl SessionError {
    /// A failure this crate owns the wording of.
    pub fn new<I, T>(key: &'static str, args: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Into<String>,
    {
        Self {
            key: Some(key),
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    /// Text that arrived already formed - an anyhow chain out of a library, a
    /// parse failure. There is nothing of ours to translate around it.
    pub fn raw(text: impl Into<String>) -> Self {
        Self {
            key: None,
            args: vec![text.into()],
        }
    }

    /// The message, in the language this translator carries.
    ///
    /// The one place a `SessionError` becomes a string for a person to read.
    pub fn text(&self, tr: &crate::ui::translator::Translator) -> String {
        match self.key {
            Some(key) => {
                let args: Vec<&str> = self.args.iter().map(String::as_str).collect();
                tr.i18n_args(key, &args)
            }
            None => self.args.first().cloned().unwrap_or_default(),
        }
    }
}

/// Where a new torrent should actually be written.
///
/// The incomplete folder keeps partial files off the destination disk until
/// they are worth having there; [`crate::bittorrent::manager`] moves them on
/// when the torrent finishes.
///
/// Only applied when the caller did not choose a folder. Someone who picked a
/// save path in the Add dialog said where they want it, and quietly writing
/// somewhere else - even temporarily - is the kind of surprise that ends with a
/// full scratch disk and no idea why.
///
/// ponytail: no per-torrent record of the intended destination, so a custom
/// save path simply opts out of the incomplete folder. Storing the intent per
/// torrent is the upgrade if anyone wants both at once.
fn incomplete_folder(cfg: &Configuration, params: &AddParams) -> Option<String> {
    if params.save_path.is_some() || !cfg.get_bool("downloads.incomplete_enabled") {
        return params.save_path.clone();
    }
    cfg.get_string("downloads.incomplete_path")
        .filter(|p| !p.is_empty())
        .or_else(|| params.save_path.clone())
}

/// Per-torrent share limits, keyed by info hash.
///
/// Only rows that set at least one of the two are returned, so the common case
/// (nobody has overridden anything) is an empty map rather than a row per
/// torrent.
fn read_share_overrides(db: &Arc<Database>) -> HashMap<String, (Option<f64>, Option<i64>)> {
    db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT info_hash, ratio_limit, seed_time_limit FROM torrent \
             WHERE ratio_limit IS NOT NULL OR seed_time_limit IS NOT NULL",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (r.get::<_, Option<f64>>(1)?, r.get::<_, Option<i64>>(2)?),
                ))
            })?
            .collect::<rusqlite::Result<HashMap<_, _>>>()?;
        Ok(rows)
    })
    .unwrap_or_default()
}

/// A name that is one path component and nothing else: no separator, no
/// `.` or `..`, nothing a filesystem would read as a way out of the folder it
/// is in. What a rename may be given from the web interface or the API.
pub(crate) fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', '\0'])
        && matches!(
            std::path::Path::new(name).components().collect::<Vec<_>>()[..],
            [std::path::Component::Normal(_)]
        )
}

/// Options for adding back a torrent that was just forgotten (files kept), so
/// it comes back where its data is and in the state it was in.
///
/// A paused torrent is checked now rather than when it is next started
/// (`verify_paused`, engine patch 0026). Forgetting a torrent deletes its stored
/// bitfield, so a paused one re-added without a check would show 0% - for a
/// recheck, the opposite of what was asked - until someone started it.
fn readd_options(paused: bool, output_folder: String) -> AddTorrentOptions {
    AddTorrentOptions {
        paused,
        verify_paused: true,
        output_folder: Some(output_folder),
        overwrite: true,
        ..Default::default()
    }
}

/// Carry out what a share limit decided.
///
/// Pausing is recorded in the database as well as done to the engine: a torrent
/// stopped for hitting its ratio must stay stopped across a restart, and
/// librqbit's own persistence is the only other thing that remembers, which the
/// queue scheduler would happily undo.
async fn apply_share_action(
    rq: &Arc<RqbitSession>,
    db: &Arc<Database>,
    meta: &Arc<Mutex<HashMap<String, TorrentMeta>>>,
    events: &EventBus,
    hash: &str,
    action: crate::bittorrent::limits::ShareAction,
) {
    use crate::bittorrent::limits::ShareAction;

    let Ok(id) = librqbit::api::TorrentIdOrHash::parse(hash) else {
        return;
    };

    match action {
        ShareAction::Pause => {
            let Some(handle) = rq.get(id) else { return };
            let name = handle.name().unwrap_or_else(|| hash.to_string());
            if let Err(err) = rq.pause(&handle).await {
                report_error(events, SessionError::new("error_pause_named", [name.clone(), format!("{err:#}")]));
                return;
            }
            tracing::info!("{name} reached its share limit and was paused");
        }
        ShareAction::Remove { with_data } => {
            let name = rq
                .get(id)
                .and_then(|h| h.name())
                .unwrap_or_else(|| hash.to_string());
            if let Err(err) = rq.delete(id, with_data).await {
                report_error(events, SessionError::new("error_remove_named", [name.clone(), format!("{err:#}")]));
                return;
            }
            forget_rows(db, meta, hash);
            tracing::info!("{name} reached its share limit and was removed");
            events.emit(SessionEvent::TorrentRemoved {
                hash: hash.to_string(),
                name,
            });
        }
    }
}

/// Drop this app's own record of a torrent: its metadata, its `torrent` row -
/// whose ON DELETE CASCADE takes its trackers, tags and file priorities - and
/// its stored magnet link, which has no foreign key for the cascade to follow.
fn forget_rows(db: &Database, meta: &Mutex<HashMap<String, TorrentMeta>>, hash: &str) {
    meta.lock().unwrap().remove(hash);
    let _ = db.with(|conn| {
        conn.execute("delete from torrent_magnet_uri where info_hash = ?1", [hash])?;
        conn.execute("delete from torrent where info_hash = ?1", [hash])
    });
}

/// Report a background failure: logged once, then handed to every subscriber.
///
/// A free function rather than a method because the tasks that raise these have
/// no `&self` - they own a cloned bus and nothing else. Logging here rather than
/// where the event is consumed means a headless build, which has no UI draining
/// anything, still gets the error in its log.
fn report_error(events: &EventBus, err: SessionError) {
    // The key and its arguments rather than a sentence: a log that says the
    // same thing whatever language the window is in is the more useful one to
    // grep, and the arguments carry the detail anyway.
    match err.key {
        Some(key) => tracing::error!("{key} {:?}", err.args),
        None => tracing::error!("{}", err.args.first().map_or("", String::as_str)),
    }
    events.emit(SessionEvent::Error(err));
}

/// Fan-out to every subscriber.
///
/// Cloned into background tasks, which have no `&self` to emit through - the
/// same reason the error queue this replaces was an `Arc<Mutex<..>>`.
#[derive(Clone, Default)]
pub struct EventBus(Arc<Mutex<Vec<std::sync::mpsc::Sender<SessionEvent>>>>);

impl EventBus {
    /// Subscribe for the lifetime of the returned receiver.
    ///
    /// These are unbounded std channels, so a subscriber that stops draining
    /// grows one. Every subscriber here drains on a timer: the UI on its
    /// refresh tick, the plugin host on its own thread.
    pub fn subscribe(&self) -> std::sync::mpsc::Receiver<SessionEvent> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.0.lock().unwrap().push(tx);
        rx
    }

    /// Deliver to everyone still listening.
    pub fn emit(&self, event: SessionEvent) {
        // A send fails only once the receiver is dropped, which is how a
        // subscriber unregisters itself - no explicit unsubscribe needed.
        self.0
            .lock()
            .unwrap()
            .retain(|tx| tx.send(event.clone()).is_ok());
    }
}

pub struct Session {
    rt: tokio::runtime::Runtime,
    // Behind RwLocks so preferences can be applied without restarting the
    // app: the whole librqbit session is torn down and rebuilt with the new
    // options, and its JSON persistence restores the torrents.
    inner: Arc<std::sync::RwLock<Arc<RqbitSession>>>,
    db: Arc<Database>,
    meta: Arc<Mutex<HashMap<String, TorrentMeta>>>,
    /// Lifecycle fan-out. Replaces a `Vec<String>` of completions that was
    /// filled inside `torrents()` and drained only by the Slint UI: a headless
    /// build never called the former and never ran the latter, so completions
    /// were both undetected and (once the web API started calling `torrents()`)
    /// accumulated forever.
    events: EventBus,
    /// Set once the bound interface has gone missing, so the pause happens on
    /// the transition rather than on every tick.
    binding_lost: Arc<std::sync::atomic::AtomicBool>,
    /// Torrents paused by the queue scheduler (as opposed to by the user).
    queue_paused: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Torrents forgotten by the engine for a moment, to be added straight
    /// back; see [`Readding`].
    readding: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Held by the running NAT-PMP/PCP mapper; see [`spawn_portmap`].
    portmap_turn: Arc<tokio::sync::Mutex<()>>,
    /// librqbit's JSON session folder (holds the per-torrent `.bitv`
    /// fastresume files), for force-recheck.
    session_path: std::path::PathBuf,
    /// The one HTTP client for anything this session fetches itself - web
    /// seeds, today. Built once from the settings, which is safe because
    /// changing the proxy already tears the whole session down and rebuilds
    /// it, so a stale client cannot outlive the setting that made it.
    http: reqwest::Client,
    /// Magnets accepted but not in the engine yet. See [`PendingMagnet`].
    magnets: MagnetFetch,
    /// Asked about every torrent before it is added - see
    /// [`Session::set_adding_hook`]. With the session it belongs to, weakly,
    /// so the add can be finished from the thread that waited for the answer.
    adding: Mutex<Option<(AddingHook, std::sync::Weak<Session>)>>,
}

/// What the plugins decided about a torrent about to be added. Every field
/// left `None` means "as it was going to be".
#[derive(Default, Debug, Clone, PartialEq)]
pub struct AddingDecision {
    /// Not added at all, and why - shown to whoever added it.
    pub reject: Option<String>,
    pub save_path: Option<String>,
    /// A label's name. One that does not exist is ignored.
    pub label: Option<String>,
    pub paused: Option<bool>,
}

/// Hands the decision back, once, from any thread. Dropped unanswered, the
/// add goes ahead as it was.
pub type AddingReply = std::sync::mpsc::Sender<AddingDecision>;

/// Told about a torrent (as JSON - the plugins' shape for it) and given the
/// reply to answer with. Must not block: the answer comes later.
pub type AddingHook = Arc<dyn Fn(serde_json::Value, AddingReply) + Send + Sync>;

/// How long an add waits for the plugins before going ahead as it was.
/// Long enough for a script that looks something up, short enough that a
/// stuck one does not swallow torrents.
const ADDING_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The Azureus-style peer id for a version string: `-NT<major><minor><patch>0-`
/// followed by 12 random bytes.
///
/// Each version component is one character from librqbit's 64-entry alphabet
/// (`0-9A-Za-z.-`), so 0.2.0 reads `-NT0200-` and 0.2.10 reads `-NT02A0-`.
/// Anything past 63 has no character to map to and librqbit unwraps a None, so
/// the clamp below is what keeps a future 0.2.64 from panicking at startup
/// rather than merely misreporting itself.
fn azureus_peer_id(version: &str) -> librqbit::Id20 {
    let mut parts = version
        .split('.')
        .map(|p| p.parse::<u8>().unwrap_or(0).min(63));
    generate_azereus_style(
        *b"NT",
        (
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            0,
        ),
    )
}

/// The interface `network.bind_interface` names, if it names one.
fn bound_interface(cfg: &Configuration) -> Option<String> {
    cfg.get_string("network.bind_interface")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Where torrents are saved unless the add says otherwise.
pub(crate) fn default_save_path(cfg: &Configuration) -> PathBuf {
    cfg.get_string("default_save_path")
        .map(PathBuf::from)
        .unwrap_or_else(Environment::get_downloads_path)
}

/// Public DHT routers joined through besides librqbit's own list.
const EXTRA_DHT_BOOTSTRAP: &[&str] = &["dht.gbitt.info:6881"];

/// Where to join the DHT, from `NANOTORRENT_DHT_BOOTSTRAP` - comma-separated
/// `host:port` - in place of the public routers, for a private network or a
/// test lab that cannot reach them. Unset or empty: librqbit's public routers
/// and EXTRA_DHT_BOOTSTRAP.
fn dht_bootstrap(value: Option<&str>) -> Vec<String> {
    let nodes: Vec<String> = value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    if !nodes.is_empty() {
        return nodes;
    }
    librqbit::dht::DHT_BOOTSTRAP.iter().chain(EXTRA_DHT_BOOTSTRAP).map(|s| s.to_string()).collect()
}

/// Work out what strict mode allows, from the settings and this machine.
///
/// Returns the restrictions to build with, or the reason not to start at all.
/// Kept next to the session because refusing to start IS the feature: a
/// component that cannot be covered must not run, and protection that is not
/// in place must stop the client rather than be quietly skipped.
fn strict_limits(cfg: &Configuration) -> Result<crate::core::netguard::Restrictions> {
    use crate::core::netguard::{Decision, Intent, decide, look_up};

    let bind_interface = bound_interface(cfg);

    let intent = Intent {
        strict: cfg.get_bool("network.strict"),
        proxy: crate::core::http::proxy_url(cfg).is_some(),
        bind_interface: bind_interface.clone(),
    };

    // Only looked up when one was named, so a machine with no VPN pays nothing
    // for enumerating its interfaces on every session rebuild.
    let facts = bind_interface.as_deref().map(look_up);

    match decide(&intent, facts) {
        Decision::Open => Ok(Default::default()),
        Decision::Restricted(limits) => {
            let off = limits.describe();
            if !off.is_empty() {
                tracing::info!("strict mode: not starting {}", off.join(", "));
            }
            Ok(limits)
        }
        Decision::Refuse(why) => {
            tracing::error!("refusing to start: {why}");
            Err(anyhow::anyhow!("{why}"))
        }
    }
}

/// Whether NAT-PMP/PCP should run, and with uTP: the UPnP switch covers all
/// three ways of asking the router (as qBittorrent's one checkbox does), and
/// strict mode stops all three.
fn portmap_wanted(cfg: &Configuration, limits: crate::core::netguard::Restrictions) -> Option<bool> {
    (cfg.get_bool("libtorrent.enable_upnp") && !limits.disable_upnp)
        .then(|| cfg.get_bool("libtorrent.enable_utp") && !limits.disable_utp)
}

/// NAT-PMP and PCP for `rq`'s ports, beside the engine's own UPnP (vendor
/// patch 0039) and for the same ones: TCP on the listening port, UDP on it
/// with uTP, UDP on the DHT's. Ends with the engine session - a settings
/// rebuild stops it, deleting its mappings, and starts the next, which waits
/// on `turn` until those deletes are done.
fn spawn_portmap(
    rt: &tokio::runtime::Handle,
    rq: &Arc<RqbitSession>,
    utp: Option<bool>,
    turn: &Arc<tokio::sync::Mutex<()>>,
) {
    use crate::bittorrent::portmap::{Proto, run};
    let (Some(utp), Some(port)) = (utp, rq.announce_port()) else {
        return;
    };
    let mut ports = vec![(Proto::Tcp, port)];
    if utp {
        ports.push((Proto::Udp, port));
    }
    if let Some(dht) = rq.get_dht().map(|d| d.listen_addr().port())
        && dht != 0
        && !ports.contains(&(Proto::Udp, dht))
    {
        ports.push((Proto::Udp, dht));
    }
    let token = rq.cancellation_token().clone();
    rt.spawn(run(ports, async move { token.cancelled().await }, turn.clone()));
}

/// Translate the settings database into librqbit's `SessionOptions`.
///
/// The one place a setting becomes engine configuration. Settings with no
/// librqbit equivalent are read and dropped here rather than at the call site,
/// so what is and is not honoured is visible in one function.
fn build_session_options(
    cfg: &Configuration,
    env: &Environment,
    limits: crate::core::netguard::Restrictions,
) -> SessionOptions {
    // Peer ID: Azureus-style `-NT-` prefix, or a fully random id (no client
    // fingerprint) in anonymous mode.
    let anonymous = cfg.get_bool("libtorrent.anonymous_mode");
    let peer_id = if anonymous {
        let mut bytes = [0u8; 20];
        rand::fill(&mut bytes[..]);
        librqbit::Id20::new(bytes)
    } else {
        azureus_peer_id(env!("CARGO_PKG_VERSION"))
    };

    // Listen port from the listen_interface table (default 6881).
    let listen_port = cfg
        .get_listen_interfaces()
        .first()
        .map(|i| i.port as u16)
        .unwrap_or(6881);

    // Whatever the speed scheduler would set right now, alternative limits
    // included - so a rebuild with them on does not start at the main limits
    // and stay there, the scheduler believing its last answer still applies.
    let (download_bps, upload_bps) = crate::bittorrent::limits::current_rates(cfg, Local::now());

    // SOCKS proxy: the same URL the HTTP client uses, so the two cannot
    // disagree about whether a proxy is in play. librqbit only parses
    // `socks5://`, and `proxy_hostnames` upgrades its tracker proxy to socks5h.
    let socks_proxy_url =
        crate::core::http::proxy_url(cfg).map(|u| u.replacen("socks5h://", "socks5://", 1));

    // eMule/PeerGuardian IP filter (port of the ipfilter.* settings) -
    // librqbit loads the blocklist itself, from a file:// or http(s) URL.
    let blocklist_url = ipfilter_url(cfg);

    SessionOptions {
        blocklist_url,
        // Bind every socket - peers, trackers, DHT, uTP - to one interface.
        //
        // Empty means today's behaviour: the OS picks a source address from
        // its routing table. Naming a VPN's interface is stronger than routing
        // torrent traffic through a proxy, because the operating system
        // enforces it rather than each component remembering to ask: when the
        // tunnel drops the interface goes with it and every bound socket fails
        // at once, instead of quietly reverting to the real address.
        bind_device_name: bound_interface(cfg),
        // librqbit 9 folds the three DHT switches into one Option - None is
        // "no DHT at all", and persistence is a field inside it.
        dht: (cfg.get_bool("libtorrent.enable_dht") && !limits.disable_dht)
            .then(|| librqbit::DhtSessionConfig {
                bootstrap_addrs: Some(dht_bootstrap(std::env::var("NANOTORRENT_DHT_BOOTSTRAP").ok().as_deref())),
                persistence: Some(librqbit::dht::DhtPersistenceConfig {
                    config_filename: Some(env.get_application_data_path().join("dht.json")),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        fastresume: true,
        persistence: Some(SessionPersistenceConfig::Json {
            folder: Some(env.get_session_state_path()),
        }),
        // Every .torrent add goes through `v2::apply` - including the ones
        // persistence makes at startup, which never pass through our own add.
        torrent_bytes_hook: Some(Arc::new(|bytes, opts| {
            crate::bittorrent::v2::apply(bytes, opts).map_err(anyhow::Error::msg)
        })),
        peer_id: Some(peer_id),
        // How peers see this client in the BEP 10 extended handshake's `v`
        // string. librqbit 9 takes it as an option (it needed a patch in 8);
        // without it peers show NanoTorrent as "rqbit" while its peer id says
        // `-NT-`, and the two identities disagree. Both derive from
        // CARGO_PKG_VERSION so they cannot drift apart. Anonymous mode needs
        // nothing extra here - patch 0003 drops `v` entirely in that mode.
        client_name_and_version: Some(crate::buildinfo::client_id()),
        // uTP (BEP 29) alongside TCP when asked for. Off by default: it is
        // a second socket, on UDP, and upstream still calls it experimental.
        listen: Some(librqbit::ListenerOptions {
            mode: if cfg.get_bool("libtorrent.enable_utp") && !limits.disable_utp {
                librqbit::ListenerMode::TcpAndUtp
            } else {
                librqbit::ListenerMode::TcpOnly
            },
            listen_addr: (std::net::Ipv6Addr::UNSPECIFIED, listen_port).into(),
            // ListenerOptions has its own copy of this, and
            // SessionOptions::ipv4_only feeds only the stream connector and
            // the DHT. Without it here the listener binds [::] regardless,
            // which on Windows cannot be pinned to a v4-only interface.
            ipv4_only: limits.ipv4_only,
            // Off when switched off, and always in strict mode: UPnP asks the
            // local router to open a port, which both announces this machine
            // on the LAN and is meaningless when the traffic leaves through a
            // tunnel anyway.
            enable_upnp_port_forwarding: cfg.get_bool("libtorrent.enable_upnp") && !limits.disable_upnp,
            ..Default::default()
        }),
        // Local service discovery (BEP 14). The preference has existed since
        // the PicoTorrent settings were imported and defaults to ON; it was
        // stored but never applied, because librqbit 8 could not do it.
        disable_local_service_discovery: !cfg.get_bool("libtorrent.enable_lsd")
            || limits.disable_lsd,
        // Strict mode with a v4-only tunnel: a v6 socket would route around
        // the binding through the ordinary interface, which is the leak the
        // binding was for.
        ipv4_only: limits.ipv4_only,
        connect: Some(librqbit::ConnectionOptions {
            proxy_url: socks_proxy_url,
            ..Default::default()
        }),
        // Proxy scope (engine patch 0004), matching PicoTorrent's opt-in
        // proxy_peers / proxy_trackers / proxy_hostnames. Only meaningful when
        // a proxy is configured above; harmless otherwise.
        proxy_peers: cfg.get_bool("libtorrent.proxy_peers"),
        proxy_trackers: cfg.get_bool("libtorrent.proxy_trackers"),
        proxy_hostnames: cfg.get_bool("libtorrent.proxy_hostnames"),
        ratelimits: LimitsConfig {
            download_bps,
            upload_bps,
        },
        // PeX toggle (engine patch 0003). The prefs checkbox stores
        // libtorrent.enable_pex; disable_pex is its inverse.
        disable_pex: !cfg.get_bool("libtorrent.enable_pex"),
        // Anonymous mode (engine patch 0003): random peer id above + suppress
        // the client version in the extended handshake.
        anonymize: anonymous,
        // Require MSE/PE encryption on outgoing connections (engine patch 0002
        // seam + bittorrent::mse).
        stream_transform: if cfg.get_bool("libtorrent.require_outgoing_encryption") {
            Some(Arc::new(crate::bittorrent::mse::MseTransform))
        } else {
            None
        },
        // Accept incoming MSE/PE peers (engine patch 0002 accept-path seam).
        // Always installed: plaintext peers pass through untouched, so this
        // only ever *adds* the ability to talk to encrypted-only peers. When
        // libtorrent.require_incoming_encryption is set, plaintext is refused.
        incoming_transform: Some(Arc::new(crate::bittorrent::mse::IncomingMseTransform {
            require: cfg.get_bool("libtorrent.require_incoming_encryption"),
        })),
        // Issue #43: ".!nT" on files that are not complete yet, as qBittorrent's
        // "Append .!qB extension to incomplete files" (patch 0027).
        default_storage_factory: Some(
            librqbit::storage::StorageFactoryExt::boxed(librqbit::storage::filesystem::FilesystemStorageFactory {
                incomplete_extension: cfg.get_bool("downloads.incomplete_extension"),
            }),
        ),
        ..Default::default()
    }
}

/// Where a torrent's file is on disk: under its own name, or - while it is not
/// finished, and ".!nT" is on or was when it was written - under that name.
/// The path as given when neither exists.
fn on_disk(path: PathBuf) -> PathBuf {
    let part = librqbit::storage::filesystem::incomplete_path(&path);
    if !path.exists() && part.exists() { part } else { path }
}

/// Move an unreadable `session.json` aside so startup can continue.
///
/// librqbit treats a *missing* index as an empty session but an *unreadable*
/// one as fatal, so a single truncated write takes the whole app down with
/// "error deserializing session database: EOF while parsing a value" and no
/// way back in. Patch 0006 stops it happening again (the write was not fsynced
/// before its rename); this is what lets an already-broken profile start.
///
/// Renamed, never deleted: it is the only record of where each torrent was
/// saving to - that lives in this file and nowhere else, as the `torrent`
/// table has no save path column. Nothing is re-added automatically for the
/// same reason: guessing a save path could send a finished download to the
/// wrong folder or trigger a full re-download.
///
/// The `<hash>.torrent` files beside it are untouched, so the torrents can be
/// re-added by hand.
fn quarantine_unreadable_session_index(session_path: &std::path::Path) {
    let index = session_path.join("session.json");

    // Only act on a file that exists AND fails to parse. A healthy index must
    // never be moved aside, and a missing one is already handled.
    match std::fs::read(&index) {
        Err(_) => return, // missing or unreadable: librqbit copes with both
        Ok(bytes) if serde_json::from_slice::<serde_json::Value>(&bytes).is_ok() => return,
        Ok(_) => {}
    }

    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let quarantined = session_path.join(format!("session.json.corrupt-{stamp}"));
    if let Err(err) = std::fs::rename(&index, &quarantined) {
        // Leave it in place: the error below is still more useful than the
        // deserialize failure the caller would otherwise hit.
        tracing::error!("cannot move the corrupt session index aside: {err}");
        return;
    }

    let orphans = std::fs::read_dir(session_path)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "torrent"))
                .count()
        })
        .unwrap_or(0);

    tracing::error!(
        "the session index was corrupt (a truncated write, usually an unclean \
         shutdown) and has been moved to {}. Starting with an empty session. \
         {orphans} torrent(s) remain in {} and can be re-added - their data is \
         intact, but their save paths were only recorded in the index.",
        quarantined.display(),
        session_path.display(),
    );
}

/// Clear the UDP port the DHT persisted in `dht.json`, keeping the routing
/// table and peer store. Port 0 makes librqbit bind an OS-assigned one.
fn reset_dht_port(path: &std::path::Path) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    let Some(obj) = json.as_object_mut() else {
        return;
    };
    obj.insert("addr".into(), "0.0.0.0:0".into());
    let _ = std::fs::write(path, json.to_string());
}

/// How many pieces the torrent has; 0 while its metadata is not known yet.
fn total_pieces(handle: &ManagedTorrent) -> u64 {
    handle.metadata.load_full().map_or(0, |m| m.lengths().total_pieces() as u64)
}

/// Every file's path inside the torrent, in metadata order; empty while the
/// metadata is not known yet.
fn relative_files(handle: &ManagedTorrent) -> Vec<PathBuf> {
    let meta = handle.metadata.load_full();
    meta.map(|m| m.file_infos.iter().map(|fi| fi.relative_filename.clone()).collect()).unwrap_or_default()
}

/// Why a torrent's files may not be put in `folder`, if they may not - the
/// write guard's answer for the first that is refused.
fn refused(folder: &str, files: &[PathBuf]) -> Option<String> {
    files
        .iter()
        .find_map(|rel| crate::core::writeguard::check(&std::path::Path::new(folder).join(rel)).err())
}

/// Move every file of a torrent from one folder to another, keeping the
/// relative structure. Uses rename, falling back to copy+delete for
/// cross-drive moves.
fn move_files(old_folder: &str, new_folder: &str, files: &[PathBuf]) -> std::io::Result<()> {
    for rel in files {
        let named = std::path::Path::new(old_folder).join(rel);
        let from = on_disk(named.clone());
        if !from.exists() {
            continue;
        }
        // Under the name it has now: an unfinished ".!nT" file stays one, and
        // is renamed when it finishes, wherever it is by then.
        let to = std::path::Path::new(new_folder).join(rel);
        let to = if from == named { to } else { librqbit::storage::filesystem::incomplete_path(&to) };
        crate::core::writeguard::check(&to).map_err(std::io::Error::other)?;
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if std::fs::rename(&from, &to).is_err() {
            std::fs::copy(&from, &to)?;
            std::fs::remove_file(&from)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum QueueKind {
    Download,
    Seed,
}

/// Which torrents the queue scheduler should pause or resume, honouring all
/// three libtorrent limits at once: `active_limit` caps the *total* running
/// torrents, while `active_downloads` / `active_seeds` cap each kind. Any
/// limit of 0 or less means unlimited.
///
/// Candidates are `(hash, queue_position, kind, running)` where `running` is
/// true for torrents currently active and false for ones the scheduler paused
/// earlier (and may now resume). Returns `(to_pause, to_resume)`. Torrents the
/// USER paused are not passed in, so they are never touched.
fn decide_queue(
    active_limit: i64,
    active_downloads: i64,
    active_seeds: i64,
    mut candidates: Vec<(String, i64, QueueKind, bool)>,
) -> (Vec<String>, Vec<String>) {
    // Lowest queue position wins the available slots.
    candidates.sort_by_key(|(_, pos, _, _)| *pos);

    let cap = |n: i64| if n <= 0 { i64::MAX } else { n };
    let (total_cap, dl_cap, seed_cap) =
        (cap(active_limit), cap(active_downloads), cap(active_seeds));

    let (mut total, mut dl, mut seed) = (0i64, 0i64, 0i64);
    let mut pause = Vec::new();
    let mut resume = Vec::new();

    for (hash, _pos, kind, running) in candidates {
        let sub_ok = match kind {
            QueueKind::Download => dl < dl_cap,
            QueueKind::Seed => seed < seed_cap,
        };
        if total < total_cap && sub_ok {
            total += 1;
            match kind {
                QueueKind::Download => dl += 1,
                QueueKind::Seed => seed += 1,
            }
            if !running {
                resume.push(hash);
            }
        } else if running {
            pause.push(hash);
        }
    }
    (pause, resume)
}

/// file://-or-http URL for the configured IP filter, if enabled and present.
fn ipfilter_url(cfg: &Configuration) -> Option<String> {
    if !cfg.get_bool("ipfilter.enabled") {
        return None;
    }
    let path = cfg.get_string("ipfilter.file_path")?;
    if path.is_empty() {
        return None;
    }
    if path.starts_with("http://") || path.starts_with("https://") {
        return Some(path);
    }
    if !std::path::Path::new(&path).exists() {
        tracing::warn!("IP filter file does not exist: {path}");
        return None;
    }
    // Absolute first: `from_file_path` refuses a relative path, and the
    // `exists` above resolved this one against the working directory.
    url::Url::from_file_path(std::path::absolute(&path).ok()?).ok().map(String::from)
}

/// Hash a folder or file into a finished .torrent, written to `output`.
///
/// Async and off the UI thread: hashing is bounded by disk speed and a large
/// folder takes minutes.
///
/// Every version goes through `torrent_create::build`, v1 included. librqbit
/// has a v1 creator, and it was used here through 0.4.3, but it lists a folder
/// in whatever order the filesystem returns (so the same folder could hash
/// differently on two machines), panics on a file name that is not UTF-8, and
/// appends one SHA-1 too many when the total size is an exact multiple of the
/// piece size - a torrent strict clients refuse. Where its output was right,
/// `build` produces the same info dict byte for byte; the tests in
/// `torrent_create` hold it to that.
async fn build_torrent(
    input: crate::bittorrent::torrent_create::CreateInput,
    output: PathBuf,
) -> Result<Vec<u8>> {
    // Hashing is blocking file I/O, so run it off the async worker.
    let bytes =
        tokio::task::spawn_blocking(move || crate::bittorrent::torrent_create::build(&input))
            .await??;
    tokio::fs::write(&output, &bytes).await?;
    Ok(bytes)
}

impl Session {
    /// Start the engine and restore whatever was running last time.
    ///
    /// Owns its own tokio runtime: every method here is synchronous with a
    /// `block_on` inside, so callers on the UI thread never see a future.
    pub fn new(env: &Environment, db: Arc<Database>, cfg: &Configuration) -> Result<Session> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .thread_name("pt-session")
            .build()?;

        let default_save_path = default_save_path(cfg);

        let limits = strict_limits(cfg)?;
        let opts = build_session_options(cfg, env, limits);

        // Before librqbit reads it: an unreadable index is fatal there, and a
        // torrent client that will not launch is worse than one that lost its
        // list. See the function for why nothing is re-added automatically.
        quarantine_unreadable_session_index(&env.get_session_state_path());

        let inner = match rt.block_on(RqbitSession::new_with_opts(default_save_path.clone(), opts))
        {
            Ok(session) => session,
            Err(err) => {
                // The DHT remembers the exact UDP port it last bound and binds
                // it again verbatim. Windows hands out chunks of the ephemeral
                // range to Hyper-V/WSL on every boot, so a port that worked
                // yesterday can come back "forbidden by its access permissions"
                // and take startup down with it. Forget the port (the routing
                // table stays) and let the OS pick a free one.
                tracing::warn!("session startup failed ({err:#}) - retrying on a fresh DHT port");
                reset_dht_port(&env.get_application_data_path().join("dht.json"));
                rt.block_on(RqbitSession::new_with_opts(
                    default_save_path,
                    build_session_options(cfg, env, limits),
                ))?
            }
        };
        let portmap_turn = Arc::default();
        spawn_portmap(rt.handle(), &inner, portmap_wanted(cfg, limits), &portmap_turn);

        // Built here so a bad proxy setting stops the session from starting
        // rather than being discovered later by a web seed going direct.
        let http = crate::core::http::client(cfg)
            .map_err(|e| anyhow::anyhow!("cannot build an HTTP client for web seeds: {e}"))?;

        let inner = Arc::new(std::sync::RwLock::new(inner));
        let meta = Arc::new(Mutex::new(HashMap::new()));
        let events = EventBus::default();
        let magnets = MagnetFetch {
            rt: rt.handle().clone(),
            inner: inner.clone(),
            db: db.clone(),
            meta: meta.clone(),
            events: events.clone(),
            pending: Arc::new(Mutex::new(HashMap::new())),
        };
        let session = Session {
            rt,
            inner,
            db,
            meta,
            events,
            binding_lost: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            queue_paused: Arc::new(Mutex::new(std::collections::HashSet::new())),
            readding: Arc::default(),
            portmap_turn,
            session_path: env.get_session_state_path(),
            http,
            magnets,
            adding: Mutex::new(None),
        };

        session.spawn_low_disk_guard(cfg);
        // Magnets still waiting for metadata have a `torrent` row and no engine
        // torrent by design - they are not what the forgetting below is for.
        let waiting = read_pending_magnets(&session.db);
        // Before the metadata is loaded, so nothing is read for a torrent that
        // is about to be forgotten.
        {
            let mut present: std::collections::HashSet<String> = session
                .rq()
                .with_torrents(|torrents| {
                    torrents
                        .map(|(_, handle)| handle.info_hash().as_string())
                        .collect()
                });
            present.extend(waiting.iter().map(|(hash, _)| hash.clone()));
            session.forget_missing_torrents(&present);
        }
        session.load_torrent_meta();
        // Heal any duplicate/gapped queue positions persisted before positions
        // were compacted on removal.
        session.normalize_queue_positions();
        session.restore_pending_magnets(&waiting);

        // Lifecycle detection, on a timer the session owns. It must not hang
        // off `torrents()`: that is called by the UI refresh tick and by web
        // API requests, so on a headless build with nothing connected it never
        // runs, and a download could finish with no event raised at all.
        session.spawn_scan_task();
        session.spawn_speed_scheduler();
        session.spawn_share_limit_guard();

        // Resume the torrents that were running when the previous session
        // shut down (librqbit persists its shutdown pause).
        let running: Vec<String> = {
            Configuration::new(session.db.clone())
                .get_persistent("session.running")
                .map(|v| {
                    v.split(',')
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        if !running.is_empty() {
            session
                .rt
                .spawn(resume_after_restore(session.rq(), running));
        }

        Ok(session)
    }

    /// The current librqbit session.
    fn rq(&self) -> Arc<RqbitSession> {
        self.inner.read().unwrap().clone()
    }

    /// Tear the librqbit session down and rebuild it with options derived
    /// from the (changed) configuration - "apply preferences without
    /// restart". Torrent state comes back through the JSON persistence.
    pub fn apply_settings(&self, env: &Environment, cfg: &Configuration) {
        // Before anything else: the rebuild below resets every engine counter,
        // and the ratio is only right afterwards if what they held is already
        // on disk.
        flush_uploads(&self.rq(), &self.meta, &self.db);

        // A refusal here keeps the session that is already running rather than
        // rebuilding into one that would leak. The settings are saved either
        // way - the user can see what they asked for and fix it - but nothing
        // goes on the network under a promise this build cannot keep.
        let limits = match strict_limits(cfg) {
            Ok(limits) => limits,
            Err(err) => {
                tracing::error!("settings not applied: {err}");
                report_error(&self.events, SessionError::raw(format!("{err}")));
                return;
            }
        };
        let opts = build_session_options(cfg, env, limits);
        let portmap = portmap_wanted(cfg, limits);
        let default_save_path = default_save_path(cfg);

        let inner_slot = self.inner.clone();
        let events = self.events.clone();
        let magnets = self.magnets.clone();
        let portmap_turn = self.portmap_turn.clone();
        let fetching = magnets.suspend_running();

        self.rt.spawn(async move {
            let old = inner_slot.read().unwrap().clone();
            // librqbit's stop() pauses everything and persists the pause -
            // remember what was running so the new session resumes it.
            let running = running_hashes(&old);
            old.stop().await;

            match RqbitSession::new_with_opts(default_save_path, opts).await {
                Ok(new_session) => {
                    *inner_slot.write().unwrap() = new_session.clone();
                    tracing::info!("session rebuilt with new settings");
                    spawn_portmap(&tokio::runtime::Handle::current(), &new_session, portmap, &portmap_turn);
                    for hash in &fetching {
                        magnets.spawn(hash);
                    }
                    resume_after_restore(new_session, running).await;
                }
                Err(err) => {
                    report_error(
                        &events,
                        SessionError::new("error_apply_settings_failed", [format!("{err:#}")]),
                    );
                }
            }
        });
    }

    /// Drop rows for torrents the engine no longer has.
    ///
    /// Removing a torrent through the application cascades - `torrent_tracker`,
    /// `torrent_tag` and `torrent_file_priority` all reference `torrent` with
    /// ON DELETE CASCADE, and foreign keys are on. This is for the times that
    /// does not happen: a session folder deleted by hand, a crash between the
    /// engine's write and ours, a profile copied from elsewhere. Those leave a
    /// `torrent` row with no torrent, and with it every per-torrent setting
    /// that hangs off it.
    ///
    /// Deleting the `torrent` row is enough - the cascade takes the rest. Run
    /// once at startup, after the engine has restored its own list, so "the
    /// engine does not have it" is a fact rather than a race.
    fn forget_missing_torrents(&self, present: &std::collections::HashSet<String>) {
        let stale: Vec<String> = self
            .db
            .with(|conn| {
                let mut stmt = conn.prepare("select info_hash from torrent")?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .unwrap_or_default()
            .into_iter()
            .filter(|hash| !present.contains(hash))
            .collect();

        if stale.is_empty() {
            return;
        }
        tracing::info!(
            "forgetting {} torrent(s) the engine no longer has",
            stale.len()
        );
        for hash in &stale {
            forget_rows(&self.db, &self.meta, hash);
        }
    }

    /// Load per-torrent metadata from the `torrent` table for torrents
    /// restored by librqbit's session persistence.
    fn load_torrent_meta(&self) {
        /// info_hash, queue position, label, added on, completed on, uploaded
        /// bytes, display name - one row of the `torrent` table, named because
        /// the tuple is unreadable.
        type MetaRow = (String, i64, Option<i32>, Option<i64>, Option<i64>, i64, Option<String>);

        let rows: Vec<MetaRow> = self
            .db
            .with(|conn| {
                let mut stmt = conn.prepare(
                    "select info_hash, queue_position, label_id, added_on, completed_on, \
                            uploaded_bytes, display_name \
                     from torrent",
                )?;
                let rows = stmt.query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                })?;
                rows.collect()
            })
            .unwrap_or_default();

        let local = |ts: Option<i64>| {
            ts.and_then(|ts| DateTime::from_timestamp(ts, 0)).map(|dt| dt.with_timezone(&Local))
        };
        let mut meta = self.meta.lock().unwrap();
        for (hash, queue_position, label_id, added_on, completed_on, uploaded, display_name) in rows {
            meta.insert(
                hash,
                TorrentMeta {
                    completed_on: local(completed_on),
                    uploaded_total: uploaded,
                    flushed_uploaded: uploaded,
                    display_name,
                    added_on: local(added_on).unwrap_or_else(Local::now),
                    label_id,
                    queue_position,
                    ..Default::default()
                },
            );
        }
    }

    /// A handle to the session runtime, for callers that need to drive their
    /// own future on it rather than through one of the methods here.
    pub fn handle(&self) -> tokio::runtime::Handle {
        self.rt.handle().clone()
    }

    /// The running half of the kill switch.
    ///
    /// `strict_limits` refuses at start-up; this catches the interface going
    /// away while the client is running, which is the case people actually
    /// hit - a VPN drops, its adapter disappears, and every socket quietly
    /// falls back to the ordinary route. Returns whether the binding is
    /// intact, for the status bar.
    ///
    /// Nothing is resumed when the interface comes back. Torrents paused here
    /// are indistinguishable from torrents the user paused, and guessing wrong
    /// would start traffic nobody asked to start.
    pub fn watch_binding(&self, cfg: &Configuration) -> bool {
        use std::sync::atomic::Ordering::Relaxed;

        let Some(name) = bound_interface(cfg).filter(|_| cfg.get_bool("network.strict")) else {
            self.binding_lost.store(false, Relaxed);
            return true;
        };

        let present = crate::core::netguard::look_up(&name).exists;
        if !crate::core::netguard::just_lost(&self.binding_lost, present) {
            return present;
        }

        tracing::error!("network interface \"{name}\" is gone - pausing everything");
        report_error(&self.events, SessionError::new("error_interface_gone", [name.clone()]));
        self.rt.block_on(pause_running(&self.rq()));
        false
    }

    /// Force recheck (port of the libtorrent force_recheck): librqbit has no
    /// direct API, so forget the torrent (keep files) and re-add it from its
    /// own metadata bytes - the fresh add hash-checks the existing data.
    pub fn recheck(&self, hash: &str) {
        let Some((handle, bytes, output_folder, paused)) = self.torrent_readd_info(hash) else {
            return;
        };
        // librqbit's fastresume file. After deleting the torrent we remove it
        // ourselves so the re-add does a FULL re-hash: librqbit only spot-checks
        // the saved bitfield, and on Windows it can fail to delete this file
        // while it's still memory-mapped - so a stale "complete" bitfield would
        // otherwise survive and the torrent would wrongly seed missing data.
        let bitv = self.session_path.join(format!("{hash}.bitv"));

        self.forget_and_readd(&handle, bytes, "error_recheck_failed", move || {
            // The forget has finished, so librqbit has dropped the mmap; the
            // file can now be removed even on Windows.
            let _ = std::fs::remove_file(&bitv);
            readd_options(paused, output_folder)
        });
    }

    /// Move storage (port of libtorrent move_storage): forget the torrent
    /// (keep files), move the data, re-add pointing at the new folder.
    pub fn move_storage(&self, hash: &str, new_folder: &str) {
        let Some((handle, bytes, old_folder, paused)) = self.torrent_readd_info(hash) else {
            return;
        };

        let files = relative_files(&handle);
        if files.is_empty() {
            return;
        }
        // Every destination before any file moves: a refusal halfway would
        // leave the data split between two folders and the re-add pointing
        // at one the engine then refuses too - the torrent gone from the list.
        if let Some(why) = refused(new_folder, &files) {
            report_error(&self.events, SessionError::new("error_move_data_failed", [why]));
            return;
        }

        let events = self.events.clone();
        let new_folder = new_folder.to_string();

        self.forget_and_readd(&handle, bytes, "error_move_failed", move || {
            if let Err(err) = move_files(&old_folder, &new_folder, &files) {
                report_error(&events, SessionError::new("error_move_data_failed", [format!("{err:#}")]));
                // Fall through and re-add at the OLD location so the torrent
                // is not lost.
            }

            let target = if on_disk(std::path::Path::new(&new_folder).join(&files[0])).exists() {
                new_folder
            } else {
                old_folder
            };
            readd_options(paused, target)
        });
    }

    /// Point a torrent at data that has already been moved, without moving
    /// anything.
    ///
    /// The counterpart to [`Session::move_storage`]: that one relocates the
    /// FILES, this one relocates the TORRENT. It is what you want when the data
    /// was moved outside the application - by hand, onto another drive, or
    /// restored from a backup to a different path - which otherwise leaves the
    /// torrent erroring or re-downloading everything it already has.
    ///
    /// Re-adding at the new folder makes librqbit verify what is there, so an
    /// intact copy comes straight back as complete, and a partial one keeps
    /// whatever pieces check out. Nothing is deleted either way: the worst case
    /// for a wrong folder is a recheck that finds nothing.
    pub fn set_location(&self, hash: &str, new_folder: &str) {
        let Some((handle, bytes, _old_folder, paused)) = self.torrent_readd_info(hash) else {
            return;
        };

        // Where the data has to be for this to be a relocation rather than a
        // fresh download.
        //
        // librqbit is handed an explicit output folder, and an explicit one is
        // used VERBATIM - it does not append the torrent's own directory the
        // way it does for its default folder. A multi-file torrent's relative
        // paths exclude that directory too (BEP 3 puts it in `info.name`), so
        // the folder wanted here is the one that DIRECTLY contains the files.
        //
        // Picking the parent instead is the easy mistake, and an expensive one:
        // the files are simply not found, empty ones are created in their place
        // and the whole torrent downloads again. So try the obvious correction
        // before giving up - if <picked>/<torrent name> is where the data
        // actually is, use that.
        let files = relative_files(&handle);
        let picked = std::path::Path::new(new_folder);
        let mut new_folder = new_folder.to_string();
        let mut first_missing = false;

        if let Some(rel) = files.first()
            && !on_disk(picked.join(rel)).exists()
        {
            let nested = handle.name().map(|n| picked.join(n));
            match nested.filter(|n| on_disk(n.join(rel)).exists()) {
                Some(n) => {
                    tracing::info!("data is one level down; using {}", n.display());
                    new_folder = n.to_string_lossy().into_owned();
                }
                None => first_missing = true,
            }
        }

        // Refused before the torrent is forgotten, which a re-add the engine
        // then refused would make permanent.
        if let Some(why) = refused(&new_folder, &files) {
            report_error(&self.events, SessionError::new("error_set_location_failed", [why]));
            return;
        }

        if first_missing {
            report_error(&self.events, SessionError::new("error_no_data_at", [new_folder.clone()]));
        }

        // The files are expected to be there already - that is the whole
        // point - so the re-add's `overwrite` is a verify, not a clobber.
        // Unless they were not found: checking a paused torrent opens its
        // files, which creates them, and a folder picked by mistake should
        // not fill up with empty ones. It is checked when it is started.
        self.forget_and_readd(&handle, bytes, "error_set_location_failed", move || {
            AddTorrentOptions {
                verify_paused: !first_missing,
                ..readd_options(paused, new_folder)
            }
        });
    }

    /// Give a torrent a name of its own, or `""` for the one in its metadata.
    ///
    /// Only the name the list shows: the info dict - and with it the info
    /// hash, and the paths of the files inside the torrent - is never touched,
    /// so this cannot break downloading or seeding.
    pub fn rename(&self, hash: &str, name: &str) {
        let name = name.trim();
        let stored = (!name.is_empty()).then(|| name.to_owned());
        if let Some(m) = self.meta.lock().unwrap().get_mut(hash) {
            m.display_name = stored.clone();
        }
        self.set_column(hash, "display_name", stored);
        tracing::info!("{hash} renamed to {name:?}");
    }

    /// The folder [`Session::rename_folder`] would rename, or `None` when
    /// there is none it safely can.
    ///
    /// A multi-file torrent's files sit in a folder of their own, which can
    /// be renamed under it. A single-file torrent has no such folder - its
    /// "folder" is wherever it was saved, the Downloads directory as like as
    /// not - and its file is named by the metadata, which the engine looks it
    /// up by, so renaming either would lose the data.
    ///
    /// And only a folder that is the torrent's own: named after it (its
    /// metadata name, or what it is shown as), or holding nothing but its
    /// files. Set Location can point a torrent at any folder that holds its
    /// files, `/mnt/media` as easily as `/mnt/media/Show`, and the former is
    /// not the torrent's to rename. The second test is what keeps a folder
    /// renamed once renameable after the shown name changes on its own.
    pub fn rename_folder_target(&self, hash: &str) -> Option<PathBuf> {
        self.folder_target(hash, false)
    }

    /// [`Self::rename_folder_target`]; with `own_files_only`, a folder counts
    /// as the torrent's only when it holds nothing but the torrent's files -
    /// its name is not enough. A plugin can set a torrent's location and its
    /// display name, so by name alone it could point a torrent at
    /// ~/Documents, call it "Documents", and rename the user's folder.
    fn folder_target(&self, hash: &str, own_files_only: bool) -> Option<PathBuf> {
        let handle = self.find(hash)?;
        let meta = handle.metadata.load_full()?;
        let folder = handle.output_folder().to_path_buf();
        if meta.file_infos.len() < 2 || !folder.is_dir() {
            return None;
        }
        let shown = self.meta.lock().unwrap().get(hash).and_then(|m| m.display_name.clone());
        let named = folder
            .file_name()
            .is_some_and(|n| [handle.name(), shown].iter().flatten().any(|s| n == s.as_str()));
        let tops: std::collections::HashSet<&std::ffi::OsStr> = meta
            .file_infos
            .iter()
            .filter_map(|f| f.relative_filename.components().next())
            .map(|c| c.as_os_str())
            .collect();
        // A top-level file still downloading can carry ".!nT" (patch 0027).
        let ours = |name: &std::ffi::OsStr| {
            tops.contains(name)
                || name
                    .as_encoded_bytes()
                    .strip_suffix(librqbit::storage::filesystem::INCOMPLETE_SUFFIX.as_bytes())
                    // SAFETY: cut just before an ASCII suffix.
                    .is_some_and(|b| tops.contains(unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(b) }))
        };
        let only_ours = || {
            std::fs::read_dir(&folder)
                .map(|entries| entries.flatten().all(|e| ours(&e.file_name())))
                .unwrap_or(false)
        };
        ((named && !own_files_only) || only_ours()).then_some(folder)
    }

    /// Rename the folder a torrent's files are in to `name`, and point the
    /// torrent at it.
    ///
    /// Synchronous, unlike the other relocations, because the caller has to
    /// know whether it worked: a failed rename is asked about (keep the new
    /// name or go back to the old one). The torrent is forgotten first, so the
    /// engine holds no file open in the folder - Windows refuses to rename one
    /// that does - and re-added afterwards at whichever folder now has the
    /// data, so a failure leaves it exactly where it was.
    ///
    /// `own_files_only` for a request from a plugin: see [`Self::folder_target`].
    pub fn rename_folder(&self, hash: &str, name: &str, own_files_only: bool) -> Result<PathBuf, String> {
        let name = name.trim();
        if !is_plain_name(name) {
            return Err(format!("{name:?} is not a folder name"));
        }
        let old = self
            .folder_target(hash, own_files_only)
            .ok_or_else(|| String::from("this torrent has no folder of its own to rename"))?;
        let new = old.with_file_name(name);
        if new == old {
            return Ok(new);
        }
        if new.exists() {
            return Err(format!("{} already exists", new.display()));
        }
        // A folder renamed to `.ssh` beside a home-folder download is a
        // folder of the torrent's files where ssh looks for keys.
        crate::core::writeguard::check(&new)?;
        let (handle, bytes, _, paused) =
            self.torrent_readd_info(hash).ok_or_else(|| String::from("the torrent is gone"))?;
        let rq = self.rq();
        let id = librqbit::api::TorrentIdOrHash::Id(handle.id());
        let _mark = Readding::new(&self.readding, handle.info_hash().as_string());
        drop(handle);

        self.rt.block_on(async move {
            rq.delete(id, false).await.map_err(|e| format!("{e:#}"))?;
            let renamed = std::fs::rename(&old, &new).map_err(|e| e.to_string());
            let at = if renamed.is_ok() { &new } else { &old };
            // The data is all there; check it in place rather than start over.
            let opts = AddTorrentOptions {
                verify_paused: true,
                ..readd_options(paused, at.to_string_lossy().into_owned())
            };
            rq.add_torrent(AddTorrent::from_bytes(bytes), Some(opts))
                .await
                .map_err(|e| format!("{e:#}"))?;
            renamed.map(|()| new.clone())
        })
    }

    /// Enforce the active-downloads / active-seeds limits (port of
    /// libtorrent's queueing): the lowest queue positions run, the rest are
    /// paused by the scheduler. Torrents paused by the USER are left alone.
    pub fn enforce_queue(
        &self,
        rows: &[TorrentStatus],
        active_limit: i64,
        active_downloads: i64,
        active_seeds: i64,
    ) {
        let mut candidates = Vec::new();

        for row in rows {
            use QueueKind::*;
            let entry = |kind, running| (row.info_hash.clone(), row.queue_position, kind, running);
            match row.state {
                State::Downloading | State::DownloadingMetadata => candidates.push(entry(Download, true)),
                State::DownloadingQueued => candidates.push(entry(Download, false)),
                State::Uploading => candidates.push(entry(Seed, true)),
                State::UploadingQueued => candidates.push(entry(Seed, false)),
                _ => {}
            }
        }

        let (pause, resume) =
            decide_queue(active_limit, active_downloads, active_seeds, candidates);

        // `pause` and `resume` are the user's too, and take a torrent out of
        // the queue's hands; the queue marks its own pauses after.
        for hash in &resume {
            self.resume(hash);
        }
        for hash in &pause {
            self.pause(hash);
        }
        self.queue_paused.lock().unwrap().extend(pause);
    }

    /// Everything needed to forget + re-add a torrent: its handle, metadata
    /// bytes, output folder and paused state.
    fn torrent_readd_info(&self, hash: &str) -> Option<(Arc<ManagedTorrent>, Vec<u8>, String, bool)> {
        let handle = self.find(hash)?;
        let bytes = handle.metadata.load_full()?.torrent_bytes.to_vec();
        let folder = handle.output_folder().to_string_lossy().into_owned();
        let paused = matches!(handle.stats().state, TorrentStatsState::Paused);
        Some((handle, bytes, folder, paused))
    }

    /// Forget a torrent - the files stay exactly where they are - and add it
    /// back from its own metadata bytes, with the options `then` returns.
    ///
    /// Every "forget and re-add" in this file goes through here - recheck,
    /// move, set location, tracker edits - and they differ only in what
    /// `then` does in between. `error_key` names the step if the forget fails.
    fn forget_and_readd(
        &self,
        handle: &ManagedTorrent,
        bytes: Vec<u8>,
        error_key: &'static str,
        then: impl FnOnce() -> AddTorrentOptions + Send + 'static,
    ) {
        let rq = self.rq();
        let events = self.events.clone();
        let id = librqbit::api::TorrentIdOrHash::Id(handle.id());
        let mark = Readding::new(&self.readding, handle.info_hash().as_string());

        self.rt.spawn(async move {
            let _mark = mark;
            if let Err(err) = rq.delete(id, false).await {
                report_error(&events, SessionError::new(error_key, [format!("{err:#}")]));
                return;
            }
            let opts = then();
            if let Err(err) = rq.add_torrent(AddTorrent::from_bytes(bytes), Some(opts)).await {
                report_error(&events, SessionError::new("error_readd_failed", [format!("{err:#}")]));
            }
        });
    }

    /// Build a .torrent file in the background (hashing can take a while) and
    /// write it to `output`; `done` gets its bytes, or why it failed, from the
    /// session runtime.
    pub fn create_torrent(
        &self,
        input: crate::bittorrent::torrent_create::CreateInput,
        output: PathBuf,
        done: impl FnOnce(Result<Vec<u8>, String>) + Send + 'static,
    ) {
        self.rt.spawn(async move {
            done(build_torrent(input, output).await.map_err(|err| format!("{err:#}")));
        });
    }

    /// The TCP port peers are accepted on, once one has been bound.
    ///
    /// This is the port announced to trackers, which is the number worth
    /// showing: with UPnP it is the one that has to be reachable.
    pub fn listen_port(&self) -> Option<u16> {
        self.rq().announce_port()
    }

    /// Add a torrent from a .torrent file's contents or a magnet link.
    ///
    /// Runs on the session runtime: for magnet links librqbit resolves the
    /// metadata before returning, which can take a long time (or forever for
    /// dead magnets), so this must never block the UI thread - and a magnet is
    /// listed as "Downloading metadata" meanwhile, see [`Session::add_magnet`].
    ///
    /// Returns true. A failure inside the engine's own task, including a
    /// v2-only file that could not be reshaped ([`crate::bittorrent::v2::apply`]),
    /// happens after this has returned and is reported as an error event
    /// instead, so a `true` means "accepted for adding", not "added".
    ///
    /// With an adding hook set (a plugin that wants a say), the add waits for
    /// its answer on a thread of its own and goes ahead from there - so it
    /// still returns at once, and a rejection arrives as an error event.
    pub fn add_torrent(&self, source: AddTorrentSource, params: AddParams) -> bool {
        let hook = self.adding.lock().unwrap().clone();
        let Some((hook, me)) = hook else {
            self.add_torrent_now(source, params);
            return true;
        };
        let info = self.adding_info(&source, &params);
        let name = info["name"].as_str().unwrap_or_default().to_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        hook(info, tx);
        let events = self.events.clone();
        // ponytail: a thread per add while a hook is set - adds come one at a
        // time from people and feeds; a pool if a watch folder ever needs one.
        let spawned = std::thread::Builder::new().name("plugin-adding".into()).spawn(move || {
            let decision = rx.recv_timeout(ADDING_WAIT).unwrap_or_else(|_| {
                tracing::warn!("no answer from the plugins about {name} in time, adding it as it was");
                AddingDecision::default()
            });
            if let Some(reason) = decision.reject {
                tracing::info!("a plugin refused {name}: {reason}");
                report_error(&events, SessionError::new("error_add_refused", [name, reason]));
                return;
            }
            // Gone means the application is closing; there is nothing left
            // to add to.
            if let Some(session) = me.upgrade() {
                let params = session.decided(params, decision);
                session.add_torrent_now(source, params);
            }
        });
        spawned.is_ok()
    }

    /// Have `hook` asked about every torrent before it is added, or stop
    /// asking with `None`. The plugin host sets it while a plugin has an
    /// `on_torrent_adding` handler.
    pub fn set_adding_hook(self: &Arc<Self>, hook: Option<AddingHook>) {
        *self.adding.lock().unwrap() = hook.map(|h| (h, Arc::downgrade(self)));
    }

    /// What a plugin is told about a torrent about to be added.
    fn adding_info(&self, source: &AddTorrentSource, params: &AddParams) -> serde_json::Value {
        // Enough files to decide by type, not every one of a 50,000-file pack.
        const FILES_MAX: usize = 1000;
        let cfg = Configuration::new(self.db.clone());
        let save_path = params
            .save_path
            .clone()
            .unwrap_or_else(|| default_save_path(&cfg).to_string_lossy().into_owned());
        let label = params
            .label_id
            .and_then(|id| self.label_names().remove(&id))
            .unwrap_or_default();
        let (name, hash, size, files, magnet) = match source {
            AddTorrentSource::TorrentFileBytes(bytes) => {
                let parsed = crate::ui::torrentfile::parse(bytes).ok();
                let hash = crate::core::bencode::dict_get(bytes, b"info")
                    .and_then(|info| crate::bittorrent::metainfo::info_hashes(info).0);
                let files: Vec<serde_json::Value> = parsed
                    .as_ref()
                    .map(|p| {
                        p.files
                            .iter()
                            .filter(|f| !f.padding)
                            .take(FILES_MAX)
                            .map(|f| serde_json::json!({ "path": f.path, "size": f.size }))
                            .collect()
                    })
                    .unwrap_or_default();
                let (name, size) = parsed.map(|p| (p.name, p.total_size)).unwrap_or_default();
                (name, hash, size, files, None)
            }
            AddTorrentSource::MagnetUri(uri) => {
                let hash = magnet_wire_hash(uri);
                let name = magnet_display_name(uri).or_else(|| hash.clone()).unwrap_or_default();
                (name, hash, 0, Vec::new(), Some(uri.clone()))
            }
        };
        serde_json::json!({
            "name": name,
            "hash": hash,
            "size": size,
            "files": files,
            "magnet": magnet,
            "save_path": save_path,
            "label": label,
            "paused": !params.start_torrent,
        })
    }

    /// `params` with what the plugins decided applied.
    fn decided(&self, mut params: AddParams, decision: AddingDecision) -> AddParams {
        if let Some(path) = decision.save_path.filter(|p| !p.trim().is_empty()) {
            params.save_path = Some(path);
        }
        if let Some(label) = decision.label {
            match label.trim() {
                "" => params.label_id = None,
                name => match self.label_id(name) {
                    Some(id) => params.label_id = Some(id),
                    None => tracing::warn!("a plugin asked for label {name:?}, which does not exist"),
                },
            }
        }
        if let Some(paused) = decision.paused {
            params.start_torrent = !paused;
        }
        params
    }

    /// [`Session::add_torrent`] with nobody left to ask.
    ///
    /// The engine's add, still running, for whoever has to wait for it - a
    /// cancelled migration cannot remove what has not landed yet. `None` for a
    /// magnet, which is in the list (waiting for metadata) on return.
    fn add_torrent_now(
        &self,
        source: AddTorrentSource,
        params: AddParams,
    ) -> Option<tokio::task::JoinHandle<()>> {
        if let AddTorrentSource::MagnetUri(uri) = &source
            && self.add_magnet(uri, &params)
        {
            return None;
        }

        let opts = fresh_add_options(&self.db, &params);

        let add = match &source {
            // A v2 or hybrid torrent is made ready by the engine's own hook,
            // `v2::apply`, on this add and every re-add after it.
            AddTorrentSource::TorrentFileBytes(bytes) => AddTorrent::from_bytes(bytes.clone()),
            // Only a link naming no hash this can read gets here - the rest go
            // through `add_magnet`. Handed to the engine as it is, which
            // parses more spellings of a magnet than this does; with no v1 or
            // v2 hash there is nothing for the magnet options to add either.
            AddTorrentSource::MagnetUri(uri) => AddTorrent::from_url(uri.clone()),
        };

        let inner = self.rq();
        let db = self.db.clone();
        let meta = self.meta.clone();
        let events = self.events.clone();

        let task = self.rt.spawn(async move {
            match inner.add_torrent(add, Some(opts)).await {
                Ok(AddTorrentResponse::Added(_, handle)) => {
                    // Its web seeds are attached by the scan task, as it goes live.
                    Self::on_torrent_added(&db, &meta, &handle.info_hash().as_string(), &source, &params);
                }
                // Already present. Still recorded - on_torrent_added only
                // inserts what is missing, and a re-added magnet refreshes its
                // stored URI - but announced separately, because silently
                // treating this as an add is what made "add 3, get 1" look
                // like torrents were being dropped.
                Ok(AddTorrentResponse::AlreadyManaged(_, handle)) => {
                    Self::on_torrent_added(&db, &meta, &handle.info_hash().as_string(), &source, &params);
                    let hash = handle.info_hash().as_string();
                    let name = handle.name().unwrap_or_else(|| hash.clone());
                    tracing::info!("already in the session, not added again: {name}");
                    events.emit(SessionEvent::TorrentDuplicate { hash, name });
                }
                Ok(AddTorrentResponse::ListOnly(_)) => {}
                Err(err) => {
                    report_error(
                        &events,
                        SessionError::new("error_add_torrent_failed", [format!("{err:#}")]),
                    );
                }
            }
        });

        // Handed over. Whether the engine then accepts it is its own
        // business, and arrives as an event rather than a return value.
        Some(task)
    }

    /// Accept a magnet straight into the list, then fetch its metadata behind
    /// it - what qBittorrent does, and what "add" means to anyone who clicked
    /// a link: the torrent is there, says "Downloading metadata", and can be
    /// stopped or removed like any other while nobody has answered yet.
    ///
    /// False when the link names no hash this can read; the caller then hands
    /// it to the engine as it is.
    fn add_magnet(&self, uri: &str, params: &AddParams) -> bool {
        let Some(hash) = magnet_wire_hash(uri) else {
            return false;
        };
        let name = magnet_display_name(uri).unwrap_or_else(|| hash.clone());

        let known = self.find(&hash).is_some()
            || self.magnets.pending.lock().unwrap().contains_key(&hash);
        if known {
            tracing::info!("already in the session, not added again: {name}");
            self.events.emit(SessionEvent::TorrentDuplicate { hash, name });
            return true;
        }

        // Written now, not when the metadata arrives: the row takes its place
        // in the queue from the moment it is added, and a restart in between
        // finds it.
        let source = AddTorrentSource::MagnetUri(uri.to_string());
        Self::on_torrent_added(&self.db, &self.meta, &hash, &source, params);

        tracing::info!("magnet added, waiting for metadata: {name}");
        self.magnets.pending.lock().unwrap().insert(
            hash.clone(),
            PendingMagnet::new(uri.to_string(), &hash, params.clone()),
        );
        if params.start_torrent {
            self.magnets.spawn(&hash);
        } else {
            // Added stopped: nothing goes on the network until it is started,
            // which is what a stopped torrent means everywhere else.
            self.magnets.save();
        }
        true
    }

    /// Bring back the magnets that were still waiting for metadata when the
    /// application last closed. Their `torrent` rows are what keep their place
    /// in the queue; the stored link and save path are what they are fetched
    /// from.
    fn restore_pending_magnets(&self, saved: &[(String, bool)]) {
        for (hash, running) in saved {
            if self.find(hash).is_some() {
                continue; // resolved just before the close
            }
            let stored: Option<(String, String)> = self
                .db
                .with(|conn| {
                    use rusqlite::OptionalExtension;
                    conn.query_row(
                        "select magnet_uri, save_path from torrent_magnet_uri where info_hash = ?1",
                        [hash],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                })
                .ok()
                .flatten();
            let Some((uri, save_path)) = stored else { continue };
            let label_id = self
                .meta
                .lock()
                .unwrap()
                .get(hash)
                .and_then(|m| m.label_id);
            let params = AddParams {
                save_path: (!save_path.is_empty()).then_some(save_path),
                start_torrent: true,
                label_id,
                ..Default::default()
            };
            self.magnets
                .pending
                .lock()
                .unwrap()
                .insert(hash.clone(), PendingMagnet::new(uri, hash, params));
            if *running {
                self.magnets.spawn(hash);
            }
        }
        self.magnets.save();
    }

    /// Resolve a magnet's metadata (file list, sizes, name) WITHOUT adding it,
    /// so the Add dialog can show its files. Uses librqbit's `list_only` mode,
    /// which fetches the info dict over DHT/peers and returns a reconstructed
    /// .torrent. The outcome is pushed to `slot` for the UI to pick up on its
    /// next tick.
    ///
    /// No timeout: the dialog does not wait for this - the magnet can be added
    /// whether or not it has answered - so it runs until it does, or until the
    /// caller aborts it through the returned handle because the dialog row it
    /// was for has gone.
    pub fn resolve_magnet(
        &self,
        uri: String,
        slot: Arc<Mutex<Vec<MagnetOutcome>>>,
    ) -> tokio::task::AbortHandle {
        // Same normalisation as the add path, so the dialog and the add agree
        // on which magnets are usable rather than failing at different points.
        let fixed = crate::bittorrent::v2::normalise_magnet(&uri);
        // Asked of the link as given: the rewrite above no longer names a v2 hash.
        let v2_only = crate::bittorrent::v2::magnet_hashes(&uri).is_v2_only();
        let inner = self.rq();
        let task = self.rt.spawn(async move {
            let mut opts = AddTorrentOptions {
                list_only: true,
                ..Default::default()
            };
            // The preview needs the same treatment as the add, or a v2-only
            // magnet would resolve in the Add dialog and then fail on commit.
            if v2_only {
                let magnet = std::sync::Arc::new(crate::bittorrent::v2::V2Magnet::default());
                opts.metadata_interceptor = Some(magnet);
            }
            let outcome = match inner.add_torrent(AddTorrent::from_url(fixed), Some(opts)).await {
                Ok(AddTorrentResponse::ListOnly(r)) => MagnetOutcome::Resolved {
                    uri,
                    bytes: r.torrent_bytes.to_vec(),
                },
                Ok(_) => MagnetOutcome::Failed { uri },
                Err(e) => {
                    tracing::warn!("magnet metadata resolve failed: {e:#}");
                    MagnetOutcome::Failed { uri }
                }
            };
            slot.lock().unwrap().push(outcome);
        });
        task.abort_handle()
    }

    /// Migrate from another client, reporting progress and stopping on demand.
    ///
    /// # Cancelling
    ///
    /// `cancel` is checked between torrents. When it is set the run stops and
    /// **rolls back**: every torrent THIS RUN added is removed again, and any
    /// setting it overwrote is put back. Torrents that were already here are
    /// untouched, and no downloaded file is ever deleted - the data belongs to
    /// the other client's download and this migration did not create it.
    ///
    /// # The one thing rolling back cannot undo
    ///
    /// `options.purge` empties the current list before anything is added, so
    /// that the "already here" check sees an empty session. Those torrents are
    /// gone before the first one arrives and nothing here kept a copy of them,
    /// so a cancelled run restores the additions but NOT the purge. The dialog
    /// that offers purging has to say so: it is the only irreversible step in
    /// the whole operation.
    pub fn migrate_from(
        &self,
        source: crate::core::migrate::Source,
        root: &std::path::Path,
        options: ImportOptions,
        cancel: &std::sync::atomic::AtomicBool,
        mut on_progress: impl FnMut(crate::core::migrate::Progress),
    ) -> Result<ImportReport> {
        use crate::core::migrate::{Phase, Progress};

        // Never the files: purged torrents were this list's, reverted ones
        // were the other client's download that this run only pointed at.
        //
        // In chunks, with progress before each, so the window keeps moving.
        // Without it the window went on saying "Reading ..." for the whole
        // purge, which on a big list looks exactly like a hang; one batch
        // would be just as silent for a whole rollback.
        let remove_chunked = |list: &[String], phase: Phase, on_progress: &mut dyn FnMut(Progress)| {
            for (i, chunk) in list.chunks(64).enumerate() {
                on_progress(Progress {
                    phase,
                    done: (i * 64).min(list.len()),
                    total: list.len(),
                    current: String::new(),
                });
                self.remove_many(chunk, false);
            }
        };
        use std::sync::atomic::Ordering;

        on_progress(Progress {
            phase: Phase::Scanning,
            done: 0,
            total: 0,
            current: source.label().to_string(),
        });
        let scan = source.scan(root, cancel)?;
        let total = scan.entries.len();

        // Before anything is added, so the "already here" check below sees an
        // empty session and nothing is skipped for colliding with a torrent
        // that is on its way out anyway.
        if options.purge {
            let all: Vec<String> = self.meta.lock().unwrap().keys().cloned().collect();
            // Someone who wanted the data gone would have removed the torrents
            // themselves - this is not the place to guess otherwise.
            remove_chunked(&all, Phase::Purging, &mut on_progress);
        }

        let existing: std::collections::HashSet<String> =
            self.meta.lock().unwrap().keys().cloned().collect();

        let mut report = ImportReport {
            failed: scan.unreadable,
            ..Default::default()
        };

        // Set here, not only inside the add loop below: a scan cancelled
        // early returns no entries at all, so the loop would never run and the
        // run would report itself as a clean import of nothing.
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
        }

        let cfg = Configuration::new(self.db.clone());
        // The journal. Only what THIS run created, so rolling back cannot
        // touch anything that was already here.
        let mut added: Vec<String> = Vec::new();
        let mut created_labels: Vec<i32> = Vec::new();
        let mut changed_settings: Vec<(String, Option<String>)> = Vec::new();
        let mut in_flight = Vec::new();

        for (i, entry) in scan.entries.into_iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                report.cancelled = true;
                break;
            }
            on_progress(Progress {
                phase: Phase::Adding,
                done: i,
                total,
                current: entry.info_hash.clone(),
            });

            if existing.contains(&entry.info_hash) {
                report.skipped += 1;
                continue;
            }
            // A label by name belongs to the other client's database; resolve
            // it here, creating one if this build has never seen that name.
            let label_id = match entry.label_name.as_deref() {
                Some(name) => Self::ensure_label(&cfg, name, &mut created_labels),
                None => entry.label_id,
            };
            // Straight to the engine, past the plugins' adding hook: these
            // are torrents moving house with their data, not new ones - a
            // plugin changing the folder would re-download them, and the
            // deferred add would land after a cancel had already reverted.
            let adding = self.add_torrent_now(
                entry.source,
                AddParams {
                    save_path: entry.save_path,
                    start_torrent: !options.paused,
                    label_id,
                    ..Default::default()
                },
            );
            report.imported += 1;
            added.push(entry.info_hash);
            in_flight.extend(adding);
        }

        if options.settings && !report.cancelled {
            match source.settings(root) {
                Ok(pairs) => {
                    for (key, value) in pairs {
                        if !crate::core::dbexport::foreign_import_may_write(&key) {
                            tracing::warn!("import: left out setting {key}, which no other client has");
                            continue;
                        }
                        // Snapshot BEFORE writing, so a later cancel can put
                        // the old value back exactly - NULL included.
                        let before = cfg.export_value(&key);
                        // A key this build does not have writes nothing, which
                        // is how "what is supported" stays a fact about the
                        // schema rather than a list to keep up to date.
                        if cfg.write_value(&key, Some(&value)) {
                            report.settings += 1;
                            if let Some(before) = before {
                                changed_settings.push((key, before));
                            }
                        }
                    }
                }
                // The torrents are already in; a settings table that cannot be
                // read is worth saying so about, not worth undoing them for.
                Err(err) => {
                    tracing::warn!("could not read {} settings: {err:#}", source.label())
                }
            }
        }

        if report.cancelled {
            // Landed first: an add still on its way into the engine when its
            // removal runs is not found, and arrives afterwards to stay.
            for task in in_flight {
                let _ = self.rt.block_on(task);
            }
            remove_chunked(&added, Phase::Reverting, &mut on_progress);
            report.reverted = added.len();
            report.imported = 0;
            for (key, value) in &changed_settings {
                cfg.write_value(key, value.as_deref());
            }
            report.settings = 0;
            // Labels this run invented now have nothing pointing at them.
            for id in created_labels {
                cfg.delete_label(id);
            }
        }

        on_progress(Progress {
            phase: Phase::Done,
            done: total,
            total,
            current: String::new(),
        });
        Ok(report)
    }

    /// The id of the label called `name`, creating it if this build has never
    /// seen it.
    ///
    /// Matched case-insensitively: "Films" and "films" are one label to a
    /// person, and importing both would split a collection in two.
    fn ensure_label(cfg: &Configuration, name: &str, created: &mut Vec<i32>) -> Option<i32> {
        let wanted = name.trim();
        if wanted.is_empty() {
            return None;
        }
        if let Some(id) = Self::find_label(cfg, wanted) {
            return Some(id);
        }
        cfg.upsert_label(&crate::core::configuration::Label {
            id: -1,
            name: wanted.to_string(),
            ..Default::default()
        });
        // Read back to learn the id the database assigned.
        let id = Self::find_label(cfg, wanted)?;
        created.push(id);
        Some(id)
    }

    /// A label's id from its name, case-insensitively.
    fn find_label(cfg: &Configuration, name: &str) -> Option<i32> {
        cfg.get_labels()
            .into_iter()
            .find(|l| l.name.eq_ignore_ascii_case(name))
            .map(|l| l.id)
    }

    /// Record a newly added torrent in the database.
    ///
    /// librqbit persists its own session state; this is the app's half - label,
    /// save path, added timestamp and the original source, none of which the
    /// engine knows or keeps.
    ///
    /// Keyed by hash rather than by handle: a magnet is recorded when it is
    /// accepted, before the engine has a handle for it, and again (harmlessly -
    /// every write here keeps what is already there) once its metadata arrives.
    fn on_torrent_added(
        db: &Arc<Database>,
        meta: &Arc<Mutex<HashMap<String, TorrentMeta>>>,
        hash: &str,
        source: &AddTorrentSource,
        params: &AddParams,
    ) {
        let hash = hash.to_string();
        let now = Local::now();

        // Only a NEW row goes to the top: this runs again for a magnet once
        // its metadata is in, and by then it may have been moved by hand.
        let (to_top, fresh) = {
            let mut meta = meta.lock().unwrap();
            let placeholder = meta.get(&hash).map(|m| m.placeholder);
            let fresh = placeholder != Some(false);
            let to_top = fresh && params.top_of_queue;
            if to_top {
                for (h, m) in meta.iter_mut() {
                    if *h != hash {
                        m.queue_position += 1;
                    }
                }
            }
            let queue_position = match (to_top, placeholder) {
                (true, _) => 0,
                (false, Some(true)) => meta[&hash].queue_position,
                (false, _) => meta.len() as i64,
            };
            let m = meta
                .entry(hash.clone())
                .or_insert(TorrentMeta { added_on: now, label_id: params.label_id, queue_position, ..Default::default() });
            // The poll got there first: keep what it counted, take the rest
            // from the add.
            if m.placeholder {
                m.label_id = params.label_id;
                m.queue_position = queue_position;
                m.placeholder = false;
            }
            (to_top, fresh)
        };

        let _ = db.with(|conn| {
            if to_top {
                conn.execute("update torrent set queue_position = queue_position + 1", [])?;
            }
            conn.execute(
                "insert into torrent (info_hash, queue_position, label_id, added_on) \
                 values (?1, case when ?4 then 0 else (select count(*) from torrent) end, ?2, ?3) \
                 on conflict (info_hash) do nothing",
                rusqlite::params![hash, params.label_id, now.timestamp(), to_top],
            )?;
            // The scan task hands these to the engine when the torrent goes
            // live, as it does a stored priority after a restart.
            if fresh {
                for (index, level) in &params.file_priorities {
                    conn.execute(
                        "insert or replace into torrent_file_priority (info_hash, file_index, priority) \
                         values (?1, ?2, ?3)",
                        rusqlite::params![hash, *index as i64, level.clamp(&PRIORITY_SKIP, &PRIORITY_MAX)],
                    )?;
                }
            }
            Ok(())
        });

        // Port of the torrent_magnet_uri table behaviour.
        if let AddTorrentSource::MagnetUri(uri) = source {
            let save_path = params.save_path.clone().unwrap_or_default();
            let _ = db.with(|conn| {
                conn.execute(
                    "insert or replace into torrent_magnet_uri (info_hash, magnet_uri, save_path) \
                     values (?1, ?2, ?3)",
                    rusqlite::params![hash, uri, save_path],
                )
            });
        }
    }

    /// Pause one torrent. Unknown hashes are ignored: the list and the engine
    /// are refreshed on a tick, so a stale row can outlive its torrent.
    pub fn pause(&self, hash: &str) {
        // By hand, so no longer the queue's: it stays paused, as "Stopped".
        self.queue_paused.lock().unwrap().remove(hash);
        // Still waiting for metadata: stopping it means no longer asking.
        let stopped = self
            .magnets
            .pending
            .lock()
            .unwrap()
            .get_mut(hash)
            .map(|entry| {
                if let Some(task) = entry.task.take() {
                    task.abort();
                }
                entry.error.clear();
            })
            .is_some();
        if stopped {
            self.magnets.save();
            return;
        }
        if let Some(handle) = self.find(hash)
            && let Err(err) = self.rt.block_on(self.rq().pause(&handle))
        {
            report_error(&self.events, SessionError::new("error_pause_failed", [format!("{err:#}")]));
        }
    }

    /// Pause or resume every torrent (issue #55): after a migration has
    /// started a whole list at once, one command rather than select-all.
    ///
    /// Pausing takes queued torrents out of the queue too, as pausing one by
    /// hand does. Resuming leaves them queued: the queue decides when they
    /// start, or "Resume all" would run past the active-torrent limits.
    pub fn set_all_paused(&self, pause: bool) {
        use crate::bittorrent::torrentstatus::State::{DownloadingQueued, UploadingQueued};
        for t in self.torrents(&HashMap::new()) {
            let queued = matches!(t.state, DownloadingQueued | UploadingQueued);
            if pause && (!t.paused || queued) {
                self.pause(&t.info_hash);
            } else if !pause && t.paused && !queued {
                self.resume(&t.info_hash);
            }
        }
    }

    /// Resume one torrent, ignoring an unknown hash.
    pub fn resume(&self, hash: &str) {
        self.queue_paused.lock().unwrap().remove(hash);
        // Started by hand, so it is also started once its metadata is in -
        // whatever the Add dialog said when it went in stopped.
        let waiting = match self.magnets.pending.lock().unwrap().get_mut(hash) {
            Some(entry) => {
                entry.params.start_torrent = true;
                entry.task.is_none()
            }
            None => false,
        };
        if waiting {
            self.magnets.spawn(hash);
            return;
        }
        if let Some(handle) = self.find(hash)
            && let Err(err) = self.rt.block_on(self.rq().unpause(&handle))
        {
            report_error(&self.events, SessionError::new("error_resume_failed", [format!("{err:#}")]));
        }
    }

    /// The announce list this torrent should be using.
    ///
    /// `torrent_tracker` holds the WHOLE list once a torrent has been edited,
    /// not just the additions. Empty means nobody has touched it, and the
    /// .torrent's own list stands.
    ///
    /// Taking ownership of the whole list is what makes "remove" possible: the
    /// announce list is not part of the info dict, so replacing it changes
    /// nothing about the torrent's identity - see patch 0019.
    fn effective_tiers(&self, hash: &str, cfg: &Configuration) -> Vec<Vec<String>> {
        let stored = cfg.tracker_tiers(hash);
        if !stored.is_empty() {
            return stored;
        }
        // First edit: seed from what the torrent is announcing to now, so a
        // removal has something to remove FROM. The engine's own tier map is
        // the source, not the flat set, so the grouping survives the first edit
        // rather than collapsing the moment anyone touches it.
        let Some(handle) = self.find(hash) else {
            return Vec::new();
        };
        self.engine_tiers(&handle)
    }

    /// The tiers the engine is announcing to. A magnet has no announce-list,
    /// so no tier structure is known: everything it has goes in one, sorted -
    /// the engine holds them as a set, which has no order of its own.
    fn engine_tiers(&self, handle: &ManagedTorrent) -> Vec<Vec<String>> {
        let tiers = self.rq().tracker_tiers_snapshot(handle.info_hash());
        if !tiers.is_empty() {
            return tiers;
        }
        let mut flat: Vec<String> = handle.shared().trackers.iter().map(|u| u.to_string()).collect();
        flat.sort();
        if flat.is_empty() { Vec::new() } else { vec![flat] }
    }

    /// Add a tracker to one torrent, and start using it.
    ///
    /// The list is stored and the torrent re-added with it. The data is left
    /// alone - the re-add points at the same folder and librqbit verifies what
    /// is there, exactly as [`Session::move_storage`] does.
    /// `tier` is which announce tier to put it in; past the end means a new
    /// tier of its own, which is how "add a tier" is spelled.
    pub fn add_tracker(&self, hash: &str, url: &str, tier: usize) -> bool {
        let cfg = Configuration::new(self.db.clone());
        let url = url.trim().to_owned();
        if !cfg.is_tracker_url(&url) {
            return false;
        }
        let mut tiers = self.effective_tiers(hash, &cfg);
        // A tracker announced from two tiers would be asked twice and counted
        // twice, so it moves rather than being duplicated.
        for existing in tiers.iter_mut() {
            existing.retain(|t| *t != url);
        }
        match tiers.get_mut(tier) {
            Some(existing) => existing.push(url),
            None => tiers.push(vec![url]),
        }
        cfg.set_trackers(hash, &tiers);
        self.readd_with_trackers(hash, &cfg);
        true
    }

    /// Replace one tracker's URL, leaving it in its tier.
    pub fn edit_tracker(&self, hash: &str, from: &str, to: &str) -> bool {
        let cfg = Configuration::new(self.db.clone());
        let to = to.trim().to_owned();
        if !cfg.is_tracker_url(&to) {
            return false;
        }
        let mut tiers = self.effective_tiers(hash, &cfg);
        let mut found = false;
        for tier in tiers.iter_mut() {
            for url in tier.iter_mut() {
                if url == from {
                    *url = to.clone();
                    found = true;
                }
            }
        }
        if !found {
            return false;
        }
        cfg.set_trackers(hash, &tiers);
        self.readd_with_trackers(hash, &cfg);
        true
    }

    /// Stop using a tracker, whether it was added by hand or came in the file.
    pub fn remove_tracker(&self, hash: &str, url: &str) {
        let cfg = Configuration::new(self.db.clone());
        let mut tiers = self.effective_tiers(hash, &cfg);
        for tier in tiers.iter_mut() {
            tier.retain(|t| t != url);
        }
        cfg.set_trackers(hash, &tiers);
        self.readd_with_trackers(hash, &cfg);
    }

    /// Re-add a torrent so its stored extra trackers take effect.
    fn readd_with_trackers(&self, hash: &str, cfg: &Configuration) {
        let Some((handle, bytes, folder, paused)) = self.torrent_readd_info(hash) else {
            return;
        };
        let tiers = cfg.tracker_tiers(hash);
        let trackers = cfg.extra_trackers(hash);

        self.forget_and_readd(&handle, bytes, "error_update_trackers_failed", move || {
            AddTorrentOptions {
                trackers: Some(trackers),
                // The stored list is the whole announce list, not additions to
                // the file's - which is what lets a tracker be removed at all.
                replace_trackers: true,
                // ...and the grouping with it, so the announce order the user
                // arranged is the one the engine uses.
                tracker_tiers: Some(tiers),
                ..readd_options(paused, folder)
            }
        });
    }

    /// Announce to every tracker again, now.
    ///
    /// The announce is part of building a torrent's peer stream, which happens
    /// when it goes live - so this stops and starts it, which is what makes the
    /// announce happen rather than a request sent on the side. librqbit has no
    /// standalone "announce now", and adding one would mean reaching into the
    /// tracker loop's timer; this reaches the same place through the front door.
    ///
    /// A paused torrent is left alone. It is not announcing, and starting it
    /// because someone asked for a reannounce would be answering a different
    /// question - a noisy one, on a torrent they had deliberately stopped.
    pub fn reannounce(&self, hash: &str) {
        let Some(handle) = self.find(hash) else {
            return;
        };
        if matches!(handle.stats().state, TorrentStatsState::Paused) {
            tracing::debug!("not reannouncing {hash}: it is paused");
            return;
        }

        if let Err(err) = self.rt.block_on(async {
            self.rq().pause(&handle).await?;
            self.rq().unpause(&handle).await
        }) {
            report_error(&self.events, SessionError::new("error_reannounce_failed", [format!("{err:#}")]));
            return;
        }
        tracing::info!("reannounced {hash}");
    }

    /// Remove a torrent, and its downloaded data when `delete_files`.
    ///
    /// Also clears the app's own row for it - otherwise the next start would
    /// restore a torrent the engine no longer has.
    pub fn remove(&self, hash: &str, delete_files: bool) {
        self.remove_many(&[hash.to_string()], delete_files);
    }

    /// Remove several torrents in one pass.
    ///
    /// The renumbering below is done ONCE, at the end, and that is the whole
    /// reason this exists. `remove` renumbers every remaining torrent after
    /// each one, which is right for a single removal and quadratic for a
    /// list: rolling back a migration of ten thousand torrents was removing
    /// them at roughly one every five seconds - hours of work for something
    /// that added them in three seconds - because each removal rewrote the
    /// positions of all ten thousand.
    pub fn remove_many(&self, hashes: &[String], delete_files: bool) {
        for hash in hashes {
            self.remove_one(hash, delete_files);
        }
        // Close the gap the removals left, otherwise the next added torrent
        // (positioned at meta.len()) collides with an existing position and two
        // rows show the same "#".
        self.normalize_queue_positions();
    }

    /// One removal, without renumbering the queue.
    fn remove_one(&self, hash: &str, delete_files: bool) {
        // Waiting for metadata, so nothing on disk and nothing in the engine -
        // unless the metadata lands in the same instant, which the fetch checks
        // for once this entry is gone.
        let waiting = self.magnets.pending.lock().unwrap().remove(hash);
        if let Some(entry) = waiting {
            if let Some(task) = entry.task {
                task.abort();
            }
            self.magnets.save();
            tracing::info!("removed before its metadata arrived: {}", entry.name);
        }

        if let Some(handle) = self.find(hash) {
            let id = librqbit::api::TorrentIdOrHash::Id(handle.id());
            if let Err(err) = self.rt.block_on(self.rq().delete(id, delete_files)) {
                report_error(&self.events, SessionError::new("error_remove_failed", [format!("{err:#}")]));
                return;
            }
        }

        forget_rows(&self.db, &self.meta, hash);
    }

    /// Move a torrent within the queue.
    ///
    /// The queue is what `active_limit` and friends work down: position 0 is
    /// started first and stopped last. Until now it could only be reordered by
    /// removing and re-adding, which is not a reordering so much as a
    /// workaround.
    ///
    /// Positions are renumbered from scratch afterwards rather than swapped in
    /// place, so a list that has drifted - two torrents on the same number
    /// after some earlier removal - comes out consistent instead of preserving
    /// the drift.
    pub fn move_in_queue(&self, hash: &str, to: QueueMove) {
        {
            let mut meta = self.meta.lock().unwrap();
            let mut order: Vec<String> = meta.keys().cloned().collect();
            order.sort_by_key(|h| meta[h].queue_position);

            let Some(at) = order.iter().position(|h| h == hash) else {
                return;
            };
            let target = queue_target(at, order.len(), to);
            if target == at {
                return;
            }

            let moved = order.remove(at);
            order.insert(target, moved);
            for (i, h) in order.iter().enumerate() {
                if let Some(m) = meta.get_mut(h) {
                    m.queue_position = i as i64;
                }
            }
        }
        // Writes the new numbers out, and is also what keeps this correct when
        // the list had duplicates to begin with.
        self.normalize_queue_positions();
    }

    /// Set one torrent's own ratio limit, or clear it.
    ///
    /// `None` writes NULL, which the share-limit guard reads as "follow the
    /// global setting" - deliberately distinct from `Some(0.0)`, which is this
    /// torrent saying it has no limit at all. A single number could not carry
    /// both meanings, which is why the column is nullable.
    pub fn set_ratio_limit(&self, hash: &str, limit: Option<f64>) {
        self.set_column(hash, "ratio_limit", limit);
        tracing::debug!(
            "{hash} ratio limit -> {}",
            limit.map_or(String::from("global"), |r| format!("{r:.2}"))
        );
    }

    /// One torrent's own share limits, as (ratio, minutes of seeding).
    ///
    /// `None` in either means it follows the global setting; `Some(0.0)` /
    /// `Some(0)` mean this torrent has no limit at all. A caller showing these
    /// in a form has to keep the two apart - which is why they are read back
    /// rather than inferred from the global values.
    pub fn share_overrides(&self, hash: &str) -> (Option<f64>, Option<i64>) {
        self.db
            .with(|conn| {
                conn.query_row(
                    "select ratio_limit, seed_time_limit from torrent where info_hash = ?1",
                    [hash],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .unwrap_or((None, None))
    }

    /// The other half of the same override: minutes of seeding, or `None` to
    /// follow the global setting. `read_share_overrides` already reads this
    /// column - until now nothing wrote it.
    pub fn set_seed_time_limit(&self, hash: &str, limit: Option<i64>) {
        self.set_column(hash, "seed_time_limit", limit);
        tracing::debug!(
            "{hash} seed time limit -> {}",
            limit.map_or(String::from("global"), |m| format!("{m}m"))
        );
    }

    /// Write one column of a torrent's row. `column` is always a literal at
    /// the call site, never input - it is spliced into the SQL.
    fn set_column(&self, hash: &str, column: &'static str, value: impl rusqlite::ToSql) {
        let _ = self.db.with(|conn| {
            conn.execute(
                &format!("update torrent set {column} = ?1 where info_hash = ?2"),
                rusqlite::params![value, hash],
            )
        });
    }

    /// Read the stored priorities for one torrent, as a map of file index to
    /// level. Files nobody has touched are absent and count as Normal.
    pub fn file_priorities(&self, hash: &str) -> HashMap<usize, i64> {
        Self::stored_priorities(&self.db, hash)
    }

    /// Whether the add has written `hash`'s `torrent` row yet.
    fn has_row(db: &Database, hash: &str) -> bool {
        db.with(|conn| conn.query_row("select 1 from torrent where info_hash = ?1", [hash], |_| Ok(())))
            .is_ok()
    }

    /// [`Self::file_priorities`], for the scan task, which has the database
    /// but no session.
    fn stored_priorities(db: &Database, hash: &str) -> HashMap<usize, i64> {
        db
            .with(|conn| {
                let mut stmt = conn.prepare(
                    "select file_index, priority from torrent_file_priority \
                     where info_hash = ?1",
                )?;
                let rows = stmt
                    .query_map([hash], |r| {
                        Ok((r.get::<_, i64>(0)? as usize, r.get::<_, i64>(1)?))
                    })?
                    .collect::<rusqlite::Result<HashMap<_, _>>>()?;
                Ok(rows)
            })
            .unwrap_or_default()
    }

    /// Set one file's priority and apply the result to the engine.
    ///
    /// Two things come out of the same table. Anything at [`PRIORITY_SKIP`] is
    /// left out of `only_files`, which is the include toggle the Files tab has
    /// always had; everything else becomes an ordering, most wanted first,
    /// which is what patch 0017 added a way to hand over.
    pub fn set_file_priority(&self, hash: &str, file_index: usize, priority: i64) {
        let priority = priority.clamp(PRIORITY_SKIP, PRIORITY_MAX);
        let stored = self.db.with(|conn| {
            match priority {
                // Normal is the default, so it is stored by NOT storing it -
                // a torrent nobody has fiddled with costs no rows at all.
                PRIORITY_NORMAL => conn.execute(
                    "delete from torrent_file_priority where info_hash = ?1 and file_index = ?2",
                    rusqlite::params![hash, file_index as i64],
                ),
                _ => conn.execute(
                    "insert into torrent_file_priority (info_hash, file_index, priority) \
                     values (?1, ?2, ?3) \
                     on conflict(info_hash, file_index) do update set priority = ?3",
                    rusqlite::params![hash, file_index as i64, priority],
                ),
            }
        });
        if let Err(e) = stored {
            tracing::warn!("{hash} file {file_index}: priority {priority} not stored: {e}");
        }
        // 0 skip, 1 normal, 2 high, 3 maximum - see the PRIORITY_ consts.
        tracing::debug!("{hash} file {file_index} set to priority {priority}");
        self.apply_file_priorities(hash);
    }

    /// Push the stored priorities into the engine, after a change.
    ///
    /// The skipped files stick - the engine keeps `only_files` across a pause
    /// and persists it. The ordering does not: it lives in the live state, so
    /// a torrent that was paused has none, and the scan task hands it over
    /// again each time a torrent goes live (see [`LiveStarts`]).
    pub fn apply_file_priorities(&self, hash: &str) {
        let Some(handle) = self.find(hash) else {
            return;
        };
        let Some(metadata) = handle.metadata.load_full() else {
            // A magnet with no info dictionary yet has no files to order.
            return;
        };
        let count = metadata.file_infos.len();
        let stored = self.file_priorities(hash);

        // Skipped files come out of the download entirely. Everything else
        // stays in, whatever its level.
        let wanted: std::collections::HashSet<usize> = (0..count)
            .filter(|i| stored.get(i).copied().unwrap_or(PRIORITY_NORMAL) != PRIORITY_SKIP)
            .collect();
        // Compared with what the engine has, not with "every file": a file
        // set back from Skip to Normal makes the set whole again, and that
        // change has to reach the engine as much as the skip did.
        let current: std::collections::HashSet<usize> = match handle.only_files() {
            Some(files) => files.into_iter().collect(),
            None => (0..count).collect(),
        };
        if wanted != current
            && let Err(err) = self
                .rt
                .block_on(self.rq().update_only_files(&handle, &wanted))
        {
            report_error(&self.events, SessionError::new("error_file_selection_failed", [format!("{err:#}")]));
            return;
        }

        handle.set_file_priorities(priority_order(count, &stored));
    }

    fn normalize_queue_positions(&self) {
        let updates: Vec<(String, i64)> = {
            let mut meta = self.meta.lock().unwrap();
            let mut order: Vec<String> = meta.keys().cloned().collect();
            order.sort_by_key(|h| meta[h].queue_position);
            order
                .into_iter()
                .enumerate()
                .map(|(i, h)| {
                    if let Some(m) = meta.get_mut(&h) {
                        m.queue_position = i as i64;
                    }
                    (h, i as i64)
                })
                .collect()
        };

        let _ = self.db.with(|conn| {
            for (hash, pos) in &updates {
                conn.execute(
                    "update torrent set queue_position = ?1 where info_hash = ?2",
                    rusqlite::params![pos, hash],
                )?;
            }
            Ok::<_, rusqlite::Error>(())
        });
    }

    /// A label's id from its name, case-insensitively. `None` when no label
    /// by that name exists - callers decide whether that is worth saying.
    pub fn label_id(&self, name: &str) -> Option<i32> {
        Self::find_label(&Configuration::new(self.db.clone()), name)
    }

    /// Every label's name by id - what [`Self::torrents`] needs to fill in
    /// `label_name`.
    pub fn label_names(&self) -> HashMap<i32, String> {
        Configuration::new(self.db.clone())
            .get_labels()
            .into_iter()
            .map(|l| (l.id, l.name))
            .collect()
    }

    /// Assign a label, or clear it with `None`. Stored by this app; librqbit
    /// has no concept of labels.
    pub fn set_label(&self, hash: &str, label_id: Option<i32>) {
        if let Some(meta) = self.meta.lock().unwrap().get_mut(hash) {
            meta.label_id = label_id;
        }

        self.set_column(hash, "label_id", label_id);
    }

    /// Whether a torrent with this info hash is in the session.
    ///
    /// The mutating methods below silently do nothing for an unknown hash,
    /// which is right for the UI (it can only ever pass hashes it just listed)
    /// but wrong for the web API, where a typo would otherwise look like a
    /// success. Cheaper than scanning `torrents()` just to find out.
    pub fn exists(&self, hash: &str) -> bool {
        self.find(hash).is_some() || self.magnets.pending.lock().unwrap().contains_key(hash)
    }

    /// The engine's own id for a torrent right now. Every forget-and-re-add
    /// hands out a new one, which is how a test knows one has finished rather
    /// than not yet started.
    #[cfg(test)]
    pub(crate) fn engine_id(&self, hash: &str) -> Option<usize> {
        self.find(hash).map(|t| t.id())
    }

    /// Look up a live torrent by info hash. `None` for an unparseable hash as
    /// well as an unknown one - both mean "nothing to act on" to every caller.
    fn find(&self, hash: &str) -> Option<Arc<ManagedTorrent>> {
        let id = librqbit::api::TorrentIdOrHash::parse(hash).ok()?;
        self.rq().get(id)
    }

    /// Session-wide transfer rates: the status bar, the title bar, the web
    /// interface and plugins.
    ///
    /// The sum of the torrents' own rates rather than librqbit's session
    /// estimator. That one averages over five seconds, the per-torrent one
    /// over half a second, so with a single torrent the title read 15 MB/s
    /// beside a row reading 9.5 (issue #45). Summed, the total is always what
    /// the rows add up to.
    pub fn session_rates(&self) -> (i64, i64) {
        let rates = self.rq().with_torrents(|torrents| {
            torrents
                .filter_map(|(_, h)| h.stats().live)
                .map(|live| (live.download_speed.mbps, live.upload_speed.mbps))
                .fold((0.0, 0.0), |(d, u), (ld, lu)| (d + ld, u + lu))
        });
        (
            (rates.0 * 1024.0 * 1024.0) as i64,
            (rates.1 * 1024.0 * 1024.0) as i64,
        )
    }

    /// DHT node count for the status bar; None when DHT is disabled.
    pub fn dht_nodes(&self) -> Option<i64> {
        self.rq()
            .get_dht()
            .map(|dht| dht.stats().routing_table_size as i64)
    }

    /// One torrent's status snapshot, or `None` for a hash not in the session.
    pub fn torrent(&self, hash: &str) -> Option<TorrentStatus> {
        self.torrents(&self.label_names())
            .into_iter()
            .find(|t| t.info_hash == hash)
    }

    /// Build status snapshots for every torrent in the session.
    pub fn torrents(&self, labels: &HashMap<i32, String>) -> Vec<TorrentStatus> {
        let rq = self.rq();
        let handles: Vec<Arc<ManagedTorrent>> =
            rq.with_torrents(|torrents| torrents.map(|(_, h)| h.clone()).collect());

        let mut result = Vec::with_capacity(handles.len());
        let mut completed_now: Vec<String> = Vec::new();
        // (hash, uploaded_total) pairs to persist once the lock is released -
        // the database must not be touched while `meta` is held.
        let mut to_flush: Vec<(String, i64)> = Vec::new();
        // Where a magnet still waiting for metadata will go. Read out here for
        // the same reason, and only when there is one to show it for.
        let default_save_path = if self.magnets.pending.lock().unwrap().is_empty() {
            String::new()
        } else {
            Configuration::new(self.db.clone())
                .get_string("default_save_path")
                .unwrap_or_default()
        };

        {
            let mut meta_map = self.meta.lock().unwrap();

            for handle in &handles {
                let hash = handle.info_hash().as_string();
                let stats = handle.stats();

                let queue_position = meta_map.len() as i64;
                // Zero and None are safe defaults here ONLY because
                // `load_torrent_meta` runs inside `new`, before any caller can
                // reach this: a torrent the engine has and this map does not is
                // therefore one with no row in the database, so it has no label
                // and no upload history to lose. Move that load later and this
                // becomes a way to overwrite both - the flush below would write
                // a session-only total over a real one.
                let meta = meta_map.entry(hash.clone()).or_insert_with(|| TorrentMeta {
                    placeholder: true,
                    added_on: Local::now(),
                    queue_position,
                    ..Default::default()
                });

                // Accumulate rather than read. The engine's counter only ever
                // covers the current session, so a rebuild or a re-add sends it
                // backwards; when it does, the live figure IS the new session's
                // whole contribution and is added as such. The ratio is from
                // that persisted total, not the engine's session figure:
                // otherwise every settings change resets it to 0.00.
                let (ratio, _) = share_reading(
                    Some(&mut *meta),
                    stats.uploaded_bytes as i64,
                    stats.progress_bytes,
                );

                // Write it back once it has moved enough to be worth a write.
                // Every tick for every torrent would be an UPDATE per torrent
                // per second; a megabyte's worth caps that at the upload rate
                // divided by a megabyte, and bounds what a crash can lose to
                // the same figure.
                const FLUSH_EVERY_BYTES: i64 = 1 << 20;
                let flush = meta.uploaded_total - meta.flushed_uploaded >= FLUSH_EVERY_BYTES;
                if flush {
                    meta.flushed_uploaded = meta.uploaded_total;
                }
                // Copied out before the borrow ends - the rows below are built
                // after `meta_map` has been handed back.
                let uploaded_total = meta.uploaded_total;
                if flush {
                    to_flush.push((hash.clone(), uploaded_total));
                }

                // Completion is detected by the scan task in `new`, not here:
                // this function is called only when something asks for the list,
                // which on a headless build may be never.

                // Record the completion timestamp for the "Completed On" column.
                if stats.finished && meta.completed_on.is_none() {
                    meta.completed_on = Some(Local::now());
                    completed_now.push(hash.clone());
                }

                let has_metadata = handle.metadata.load().is_some();
                let paused = matches!(stats.state, TorrentStatsState::Paused);

                let state = match stats.state {
                    TorrentStatsState::Initializing { .. } => State::CheckingFiles,
                    TorrentStatsState::Error => State::Error,
                    TorrentStatsState::Paused => {
                        let queued = self.queue_paused.lock().unwrap().contains(&hash);
                        match (stats.finished, queued) {
                            (true, true) => State::UploadingQueued,
                            (true, false) => State::UploadingPaused,
                            (false, true) => State::DownloadingQueued,
                            (false, false) => State::DownloadingPaused,
                        }
                    }
                    TorrentStatsState::Live => {
                        if !has_metadata {
                            State::DownloadingMetadata
                        } else if stats.finished {
                            State::Uploading
                        } else {
                            State::Downloading
                        }
                    }
                };

                let (down_rate, up_rate, peers_current, eta) = stats
                    .live
                    .as_ref()
                    .map(|live| {
                        let down = live.download_speed.mbps * 1024.0 * 1024.0;
                        let up = live.upload_speed.mbps * 1024.0 * 1024.0;
                        let remaining = stats.total_bytes.saturating_sub(stats.progress_bytes);
                        let eta = if down > 1.0 && remaining > 0 {
                            Some(std::time::Duration::from_secs_f64(remaining as f64 / down))
                        } else {
                            None
                        };
                        (
                            down as i64,
                            up as i64,
                            live.snapshot.peer_stats.live as i64,
                            eta,
                        )
                    })
                    .unwrap_or((0, 0, 0, None));

                // Computed on the first tick that has metadata, then reused.
                // A magnet has no info dict until it resolves, so this stays
                // None and the panel falls back to showing the id.
                if meta.info_hashes.is_none()
                    && let Ok(computed) =
                        handle.with_metadata(|m| metainfo::info_hashes(&m.info_bytes))
                {
                    meta.info_hashes = Some(computed);
                }
                let (info_hash_v1, info_hash_v2) = meta.info_hashes.clone().unwrap_or_default();

                let progress = if stats.total_bytes > 0 {
                    stats.progress_bytes as f32 / stats.total_bytes as f32
                } else {
                    0.0
                };

                let output_folder = handle.output_folder().to_string_lossy().into_owned();

                // Real seed counts + availability from the per-peer bitfields
                // (per_peer_have_pieces visibility patch). Availability is the
                // "distributed copies" approximation: the sum of every
                // connected peer's completion fraction.
                let total_pieces = total_pieces(handle);
                let (seeds_current, availability) = match (handle.live(), total_pieces) {
                    (Some(live), total) if total > 0 => {
                        let peers = live.per_peer_have_pieces();
                        let seeds = peers.iter().filter(|(_, have)| *have >= total).count();
                        let avail: f32 = peers
                            .iter()
                            .map(|(_, have)| *have as f32 / total as f32)
                            .sum();
                        (seeds as i64, avail)
                    }
                    _ => (0, -1.0),
                };
                // The engine's live count includes seeds - the Peers column
                // shows the non-seed peers, like the original.
                let peers_current = (peers_current - seeds_current).max(0);

                // The swarm, as the "(N)" half of each column: the most seeds
                // and leechers any tracker reported in its last announce or
                // scrape (`complete` / `incomplete`, kept per tracker by the
                // vendored tracker-comms). The largest rather than a sum,
                // because trackers overlap and summing counts a peer once per
                // tracker it announces to. Never below what is connected -
                // a tracker's figure lags, and a torrent with no tracker or
                // no answer yet has only its connections to go on. A paused
                // torrent's figures are stale, as on the Trackers tab.
                let (swarm_seeds, swarm_leechers) = if paused {
                    (0, 0)
                } else {
                    rq.tracker_stats_snapshot(handle.info_hash()).iter().fold(
                        (0, 0),
                        |(s, l), (_, stat)| {
                            (s.max(stat.seeders.unwrap_or(0)), l.max(stat.leechers.unwrap_or(0)))
                        },
                    )
                };
                let seeds_total = seeds_current.max(swarm_seeds.into());
                let peers_total = peers_current.max(swarm_leechers.into());

                result.push(TorrentStatus {
                    added_on: meta.added_on,
                    all_time_download: stats.progress_bytes as i64,
                    all_time_upload: uploaded_total,
                    availability,
                    completed_on: meta.completed_on,
                    download_payload_rate: down_rate,
                    error: stats.error.clone().unwrap_or_default(),
                    eta,
                    info_hash_v1,
                    info_hash_v2,
                    info_hash: hash.clone(),
                    label_id: meta.label_id,
                    label_name: meta
                        .label_id
                        .and_then(|id| labels.get(&id).cloned())
                        .unwrap_or_default(),
                    name: meta
                        .display_name
                        .clone()
                        .or_else(|| handle.name())
                        .unwrap_or_else(|| hash.clone()),
                    paused,
                    peers_current,
                    peers_total,
                    progress,
                    queue_position: meta.queue_position,
                    ratio: ratio as f32,
                    save_path: output_folder,
                    seeds_current,
                    seeds_total,
                    state,
                    total_wanted: stats.total_bytes as i64,
                    total_wanted_remaining: stats.total_bytes.saturating_sub(stats.progress_bytes)
                        as i64,
                    upload_payload_rate: up_rate,
                });
            }

            // Magnets the engine does not have yet. A hash it does have is
            // one whose metadata landed a moment ago and is already listed
            // above.
            let pending = self.magnets.pending.lock().unwrap();
            let live: std::collections::HashSet<String> =
                result.iter().map(|r| r.info_hash.clone()).collect();
            for (hash, entry) in pending.iter().filter(|(h, _)| !live.contains(*h)) {
                let meta = meta_map.get(hash);
                let running = entry.task.is_some();
                let label_id = meta.and_then(|m| m.label_id);
                // Everything not set here is zero: nothing is known about a
                // torrent before its metadata arrives.
                result.push(TorrentStatus {
                    added_on: meta.map_or_else(Local::now, |m| m.added_on),
                    availability: -1.0,
                    error: entry.error.clone(),
                    info_hash: hash.clone(),
                    label_id,
                    label_name: label_id
                        .and_then(|id| labels.get(&id).cloned())
                        .unwrap_or_default(),
                    name: meta
                        .and_then(|m| m.display_name.clone())
                        .unwrap_or_else(|| entry.name.clone()),
                    paused: !running,
                    queue_position: meta.map_or(i64::MAX, |m| m.queue_position),
                    save_path: entry
                        .params
                        .save_path
                        .clone()
                        .unwrap_or_else(|| default_save_path.clone()),
                    // Stopped reads as stopped, the way a paused torrent does,
                    // so the queue scheduler can start it again; one that gave
                    // up says why.
                    state: if running {
                        State::DownloadingMetadata
                    } else if !entry.error.is_empty() {
                        State::Error
                    } else {
                        State::DownloadingPaused
                    },
                    ..Default::default()
                });
            }
        }

        for hash in completed_now {
            self.set_column(&hash, "completed_on", Local::now().timestamp());
        }

        // After the lock is back, not during: the write is one transaction for
        // the whole tick.
        write_uploads(&self.db, &to_flush);

        // Queue order, so a list nobody has sorted is the same on every start:
        // librqbit hands the torrents out of a HashMap, whose order changes
        // from run to run. Magnets with no queue slot yet are i64::MAX - last.
        result.sort_by_key(|t| t.queue_position);
        result
    }

    /// Listen for torrent lifecycle events until the receiver is dropped.
    pub fn subscribe(&self) -> std::sync::mpsc::Receiver<SessionEvent> {
        self.events.subscribe()
    }

    /// Report a failure from outside the session, where every other one
    /// goes: the log, the window and the web interface.
    pub fn report(&self, err: SessionError) {
        report_error(&self.events, err);
    }

    /// Keep the live rate limits in step with the alternative-limits switch
    /// and the schedule.
    ///
    /// librqbit takes new limits on the running session, so this changes speed
    /// without the rebuild that `apply_settings` does - which matters because a
    /// schedule flips twice a day and rebuilding would drop every connection
    /// each time.
    ///
    /// Settings are re-read every tick rather than captured at spawn: the
    /// toolbar toggle writes the setting and expects the effect immediately,
    /// and a rebuild is exactly what this exists to avoid.
    fn spawn_speed_scheduler(&self) {
        let inner = self.inner.clone();
        let db = self.db.clone();

        self.rt.spawn(async move {
            let cfg = Configuration::new(db);
            // What was last pushed into the session, so an unchanged answer
            // costs one comparison instead of a write per second.
            let mut applied: Option<(Option<NonZeroU32>, Option<NonZeroU32>)> = None;

            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;

                let wanted = crate::bittorrent::limits::current_rates(&cfg, Local::now());
                if applied == Some(wanted) {
                    continue;
                }
                applied = Some(wanted);

                let (down, up) = wanted;
                let rq = inner.read().unwrap().clone();
                rq.ratelimits.set_download_bps(down);
                rq.ratelimits.set_upload_bps(up);
                tracing::info!(
                    "rate limits now {} down / {} up",
                    down.map_or(String::from("unlimited"), |b| format!("{} B/s", b)),
                    up.map_or(String::from("unlimited"), |b| format!("{} B/s", b))
                );
            }
        });
    }

    /// Stop seeding torrents that have met their share limit.
    ///
    /// Every ten seconds rather than every second: a ratio does not move fast
    /// enough to care, and the action taken can delete files, so the cheaper
    /// mistake is to act a moment late.
    ///
    /// Only torrents that have finished are considered. A torrent still
    /// downloading can already be over its ratio - a re-added one starts with
    /// its old upload total - and stopping it before it has the data would be
    /// the opposite of what the setting asks for.
    fn spawn_share_limit_guard(&self) {
        let inner = self.inner.clone();
        let db = self.db.clone();
        let meta = self.meta.clone();
        let events = self.events.clone();

        self.rt.spawn(async move {
            let cfg = Configuration::new(db.clone());

            loop {
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;

                // Upload totals ride along on this wake-up. torrents() also
                // writes them, but only when something asks for the list - a
                // headless run, or a window hidden in the tray, may never - so
                // without this a crash lost the whole session's uploads.
                flush_uploads(&inner.read().unwrap().clone(), &meta, &db);

                let global = crate::bittorrent::limits::ShareLimits::global(&cfg);
                // Nothing configured globally is the common case, and reading
                // every torrent's overrides to discover that would be waste -
                // but a torrent may still carry its own limit, so this only
                // skips the work when the table is empty too.
                let overrides = read_share_overrides(&db);
                if global.ratio.is_none() && global.seed_minutes.is_none() && overrides.is_empty() {
                    continue;
                }

                let rq = inner.read().unwrap().clone();
                let now = Local::now();

                // Collected before acting: removing a torrent while iterating
                // the session's own list is asking for trouble.
                let done: Vec<(String, crate::bittorrent::limits::ShareAction)> =
                    rq.with_torrents(|torrents| {
                        torrents
                            .filter_map(|(_, handle)| {
                                let stats = handle.stats();
                                if !stats.finished
                                    || matches!(stats.state, TorrentStatsState::Paused)
                                {
                                    return None;
                                }
                                let hash = handle.info_hash().as_string();

                                let (ratio, completed_on) = share_reading(
                                    meta.lock().unwrap().get_mut(&hash),
                                    stats.uploaded_bytes as i64,
                                    stats.progress_bytes,
                                );
                                // Seeding time is measured from completion,
                                // which is what the column records. A torrent
                                // that has never completed in this profile has
                                // none, and is left alone rather than treated
                                // as having seeded forever.
                                let seeded = completed_on.map(|at| (now - at).num_minutes());

                                let limits = match overrides.get(&hash) {
                                    Some((ratio_limit, time_limit)) => {
                                        global.with_overrides(*ratio_limit, *time_limit)
                                    }
                                    None => global,
                                };
                                limits
                                    .reached(ratio, seeded.unwrap_or(0))
                                    .then_some((hash, limits.action))
                            })
                            .collect()
                    });

                for (hash, action) in done {
                    apply_share_action(&rq, &db, &meta, &events, &hash, action).await;
                }
            }
        });
    }

    /// Pause everything before the disk fills, if the setting asks for it.
    ///
    /// This exists because running out of space is not a recoverable error
    /// part-way through: librqbit logs a write failure per file per torrent and
    /// keeps going, so a full disk produces hundreds of log lines, a torrent
    /// whose data is now wrong, and - if the session index happens to be
    /// rewritten at the wrong moment - a profile that will not start at all.
    /// Stopping early is the only cheap defence.
    ///
    /// The limit is a percentage of the volume holding the default save path,
    /// which is what PicoTorrent's setting meant. Torrents saved elsewhere are
    /// not checked; per-torrent volumes would mean one stat per torrent per
    /// tick for a case nobody has asked for.
    ///
    /// ponytail: polls every 30s. A filesystem watch would be prompter but is
    /// three platform implementations for a threshold nobody sits exactly on;
    /// 30s is well inside the time it takes to write a torrent's worth of data.
    fn spawn_low_disk_guard(&self, cfg: &Configuration) {
        let enabled = cfg.get_bool("pause_on_low_disk_space");
        if !enabled {
            return;
        }
        // Below 0 or above 100 can never trigger or always would; treat a
        // nonsense value as the default rather than acting on it.
        let limit = cfg
            .get_int("pause_on_low_disk_space_limit")
            .filter(|p| (0..=100).contains(p))
            .unwrap_or(5) as f64;

        let path = default_save_path(cfg);

        let inner = self.inner.clone();
        let events = self.events.clone();

        self.rt.spawn(async move {
            // Edge-triggered: pause once on the way down, and only arm again
            // once there is room. Without this it would re-pause and re-toast
            // every 30 seconds for as long as the disk stayed full.
            let mut tripped = false;

            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;

                // None is "cannot tell" - a removable drive, a path that has
                // gone away. Never pause on that.
                let Some(free) = crate::core::utils::free_space_percent(&path) else {
                    continue;
                };

                if free >= limit {
                    tripped = false;
                    continue;
                }
                if tripped {
                    continue;
                }
                tripped = true;

                let rq = inner.read().unwrap().clone();
                let paused = pause_running(&rq).await;
                if paused == 0 {
                    continue;
                }

                // Same channel as every other background failure, so it
                // reaches the UI as a toast and the web API's /errors.
                report_error(
                    &events,
                    SessionError::new(
                        "error_disk_low",
                        [
                            format!("{free:.1}"),
                            path.display().to_string(),
                            format!("{limit:.0}"),
                            paused.to_string(),
                        ],
                    ),
                );
            }
        });
    }

    /// Poll the live torrent set once a second and emit what changed.
    ///
    /// Diffing rather than hooking each mutation: `add_torrent`, `remove`, the
    /// web API and a plugin calling in all end up here, and a torrent that
    /// librqbit finishes on its own has no call site to hook in the first
    /// place.
    ///
    /// ponytail: a 1s poll over every handle. Fine for the hundreds of torrents
    /// a desktop client holds; if someone runs thousands headless, have
    /// librqbit push state changes instead of walking the set.
    fn spawn_scan_task(&self) {
        let http = self.http.clone();
        let inner = self.inner.clone();
        let events = self.events.clone();
        let meta = self.meta.clone();
        let db = self.db.clone();
        let readding = self.readding.clone();

        // What the engine restored, taken now rather than on the first tick.
        // The restore has already happened - it is synchronous inside
        // `new_with_opts`, which `forget_missing_torrents` relies on too - so
        // anything that appears after this point was added in this run.
        //
        // The first tick used to be the baseline instead, and that swallowed
        // every torrent added within a second of startup: the one a
        // double-clicked .torrent opens the program with never raised an
        // "added", so no toast, and no plugin's on_added.
        let startup: HashMap<String, String> = self.rq().with_torrents(|torrents| {
            torrents
                .map(|(_, handle)| {
                    let hash = handle.info_hash().as_string();
                    let name = handle.name().unwrap_or_else(|| hash.clone());
                    (hash, name)
                })
                .collect()
        });

        self.rt.spawn(async move {
            // Owned by the task, not by `meta`: this is "what the previous tick
            // saw", which is nobody else's business and must not be confused
            // with the persisted per-torrent metadata.
            let mut live: HashMap<String, String> = startup.clone();
            let mut finished: std::collections::HashSet<String> = std::collections::HashSet::new();

            // Torrents that had already completed before this run started.
            //
            // `primed` alone is not enough. It skips the FIRST tick, but a
            // torrent restored from the previous run reports finished=false
            // while librqbit verifies it, and flips to true a tick or two
            // later - which is indistinguishable from a real completion. On a
            // client holding a shelf of finished torrents that is a burst of
            // "download complete" notifications on every launch.
            //
            // Read once, here, rather than consulted per tick: the stats loop
            // writes `completed_on` the moment it sees a torrent finish, so a
            // genuine first completion would race it and be swallowed too.
            //
            // Each entry suppresses exactly ONE completion - the one that ends
            // startup verification - and is then dropped, so a later recheck
            // still announces when it finishes again.
            let mut preexisting: std::collections::HashSet<String> = meta
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, m)| m.completed_on.is_some())
                .map(|(hash, _)| hash.clone())
                .collect();
            let mut primed = false;
            let mut starts = LiveStarts::default();

            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;

                // Re-read every tick: applying preferences swaps the whole
                // librqbit session out from under us.
                let rq = inner.read().unwrap().clone();
                let snapshot: Vec<(String, String, bool, Arc<ManagedTorrent>)> =
                    rq.with_torrents(|torrents| {
                        torrents
                            .map(|(_, handle)| {
                                let hash = handle.info_hash().as_string();
                                let name = handle.name().unwrap_or_else(|| hash.clone());
                                (hash, name, handle.stats().finished, handle.clone())
                            })
                            .collect()
                    });

                // A hybrid caught with v1 and v2 hashes for different data:
                // every piece fails one half or the other, so it would only
                // ever re-download and drop the peers that sent it. Stopped,
                // and said why, as libtorrent does.
                for bad in crate::bittorrent::v2::take_inconsistent(|b| snapshot.iter().any(|(.., h)| b.is_of(h))) {
                    if let Some((_, name, _, handle)) = snapshot.iter().find(|(.., h)| bad.is_of(h)) {
                        match rq.pause(handle).await {
                            Ok(()) => report_error(&events, SessionError::new("error_hybrid_inconsistent", [name.clone()])),
                            // Still checking its files, say: again next tick.
                            Err(e) => {
                                tracing::debug!("pausing inconsistent hybrid {}: {e:#}", bad.id);
                                crate::bittorrent::v2::mark_inconsistent(bad);
                            }
                        }
                    }
                }

                // A hybrid whose piece layers came in from peers: the pieces
                // it already had are checked against v2 too, then the layers
                // kept. Off the tick - that can read the whole torrent once.
                for done in crate::bittorrent::v2::take_layered(|l| snapshot.iter().any(|(.., h)| l.is_of(h))) {
                    if let Some((.., handle)) = snapshot.iter().find(|(.., h)| done.is_of(h)) {
                        let (rq, handle) = (rq.clone(), handle.clone());
                        tokio::spawn(async move { crate::bittorrent::v2::finish_layered(&rq, &handle, done).await });
                    }
                }

                let mut seen: HashMap<String, String> = HashMap::new();
                for (hash, name, is_finished, handle) in snapshot {
                    // The engine lists a torrent as soon as it has it, and the
                    // add writes its `torrent` row only once the engine's add
                    // returns. Caught in between, it is not announced yet -
                    // next tick it is: whoever hears "added" may set a file
                    // priority or a tag at once, and those rows reference
                    // that one.
                    if !live.contains_key(&hash) && !Self::has_row(&db, &hash) {
                        continue;
                    }
                    // Just started, so its file ordering went with the old
                    // live state. Skipped files need nothing: the engine keeps
                    // those across a pause.
                    if starts.started(&hash, handle.live().as_ref()) {
                        let stored = Self::stored_priorities(&db, &hash);
                        if !stored.is_empty()
                            && let Some(metadata) = handle.metadata.load_full()
                        {
                            handle.set_file_priorities(priority_order(
                                metadata.file_infos.len(),
                                &stored,
                            ));
                        }
                        // BEP 19/17, on every start rather than only on the
                        // add: a restart, a re-add (recheck, move, tracker
                        // edit) and a rebuilt engine all bring a torrent back
                        // without passing through the add, and its web seeds
                        // went with the live state it had.
                        if !is_finished && let Some(metadata) = handle.metadata.load_full() {
                            crate::bittorrent::webseed::spawn_all(
                                rq.clone(),
                                &handle,
                                &metadata.torrent_bytes,
                                http.clone(),
                            );
                        }
                    }

                    if !live.contains_key(&hash) {
                        events.emit(SessionEvent::TorrentAdded {
                            hash: hash.clone(),
                            name: name.clone(),
                        });
                    }
                    // For a torrent restored from the previous run, the first
                    // tick only establishes what was already finished -
                    // otherwise anything complete would raise a completion on
                    // every launch. One added in this run has no such history.
                    if (primed || !startup.contains_key(&hash))
                        && is_finished
                        && !finished.contains(&hash)
                    {
                        if preexisting.remove(&hash) {
                            tracing::debug!(
                                "{name} finished verifying; it was already complete"
                            );
                        } else {
                            tracing::info!("torrent finished: {name}");
                            events.emit(SessionEvent::TorrentCompleted {
                                hash: hash.clone(),
                                name: name.clone(),
                            });
                        }
                    }

                    if is_finished {
                        finished.insert(hash.clone());
                    } else {
                        // A recheck can un-finish a torrent; let it complete again.
                        finished.remove(&hash);
                    }
                    seen.insert(hash, name);
                }

                for (hash, name) in &live {
                    if !seen.contains_key(hash) && readding.lock().unwrap().contains(hash) {
                        seen.insert(hash.clone(), name.clone());
                    } else if !seen.contains_key(hash) {
                        events.emit(SessionEvent::TorrentRemoved {
                            hash: hash.clone(),
                            name: name.clone(),
                        });
                        finished.remove(hash);
                    }
                }

                starts.0.retain(|hash, _| seen.contains_key(hash));
                live = seen;
                primed = true;
            }
        });
    }

    /// One file of a torrent, opened for reading over a channel of byte chunks.
    ///
    /// `range` is an inclusive byte range, clamped to the file. `None` is the
    /// whole file. Returns `None` when the torrent, the file index or the
    /// metadata is not there - all of which mean "nothing to stream".
    ///
    /// The reader is spawned on the session runtime deliberately. librqbit's
    /// `FileStream` performs its disk reads through `spawner.block_in_place`,
    /// and that spawner enables `tokio::task::block_in_place` because the
    /// session runtime is multi-threaded - calling it from a current-thread
    /// runtime panics, and an actix worker is a current-thread runtime. So the
    /// polling stays here and only bytes cross over.
    ///
    /// The channel bound is the backpressure: a player that stops reading stops
    /// the reader, which stops the stream holding librqbit's blocking permit
    /// busy. Dropping the receiver ends the task.
    pub fn stream_file(
        &self,
        hash: &str,
        file_id: usize,
        range: Option<(u64, u64)>,
    ) -> Option<FileStreamOpen> {
        let handle = self.find(hash)?;
        let metadata = handle.metadata.load_full()?;
        let info = metadata.file_infos.get(file_id)?;
        let file_len = info.len;
        let name = info
            .relative_filename
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| String::from("file"));

        // An empty file has nothing to serve, and `end` below would underflow.
        if file_len == 0 {
            return None;
        }
        let (start, end) = match range {
            Some((from, to)) => (from.min(file_len - 1), to.min(file_len - 1)),
            None => (0, file_len - 1),
        };
        if start > end {
            return None;
        }

        // Four 64 KiB chunks in flight. Enough that a read is usually ready when
        // the socket wants one, small enough that abandoning a stream does not
        // leave a megabyte of already-read film sitting in memory.
        let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<Vec<u8>>>(4);

        self.rt.spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncSeekExt};

            let mut stream = match handle.stream(file_id).await {
                Ok(s) => s,
                Err(e) => {
                    let _ = tx
                        .send(Err(std::io::Error::other(format!("{e:#}"))))
                        .await;
                    return;
                }
            };
            if start > 0
                && let Err(e) = stream.seek(std::io::SeekFrom::Start(start)).await
            {
                let _ = tx.send(Err(e)).await;
                return;
            }

            let mut remaining = end - start + 1;
            let mut buf = vec![0u8; 64 * 1024];
            while remaining > 0 {
                let want = remaining.min(buf.len() as u64) as usize;
                match stream.read(&mut buf[..want]).await {
                    // EOF before the range was satisfied. The file shrank or the
                    // torrent went away; either way there is no more to send.
                    Ok(0) => break,
                    Ok(n) => {
                        remaining -= n as u64;
                        if tx.send(Ok(buf[..n].to_vec())).await.is_err() {
                            // The client hung up.
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e)).await;
                        break;
                    }
                }
            }
        });

        Some(FileStreamOpen { name, file_len, start, end, chunks: rx })
    }

    /// The tracker tiers a torrent announces to, as plain URLs.
    ///
    /// The rows behind the Trackers tab carry a translated status string, which
    /// is the wrong thing to hand a plugin: branching on it would work in
    /// English and quietly stop working in the other 75 languages. Tiers of URLs
    /// are what an editing plugin actually wants.
    pub fn tracker_tiers(&self, hash: &str) -> Vec<Vec<String>> {
        self.effective_tiers(hash, &Configuration::new(self.db.clone()))
    }

    /// Where one of a torrent's files is on disk.
    ///
    /// `relative_filename` is relative to the torrent's own output folder, and
    /// that folder is not the save path a torrent was added with - a multi-file
    /// torrent is wrapped in a directory named after it. Asking librqbit which
    /// folder it chose is the only answer that stays right through a move.
    ///
    /// `None` for a torrent that is gone, or an index that is not one of its
    /// files. Nothing here checks the file EXISTS: a torrent that has not
    /// started has no files yet, and whoever is opening one finds that out in
    /// its own way.
    ///
    /// The join is unguarded on purpose: patch 0022 refuses a torrent whose
    /// path components are not plain names, so `relative_filename` cannot
    /// carry the drive prefix that would make `join` discard the folder. That
    /// guarantee is the patch's whole point - before it, this function was the
    /// one reader with no check of its own.
    pub fn file_path(&self, hash: &str, index: usize) -> Option<std::path::PathBuf> {
        let handle = self.find(hash)?;
        let metadata = handle.metadata.load_full()?;
        let relative = &metadata.file_infos.get(index)?.relative_filename;
        Some(on_disk(handle.output_folder().join(relative)))
    }

    /// File list for the Files tab.
    pub fn files(&self, hash: &str) -> Vec<FileEntry> {
        let Some(handle) = self.find(hash) else {
            return Vec::new();
        };

        let stats = handle.stats();
        let only_files = handle.only_files();

        let Some(metadata) = handle.metadata.load_full() else {
            return Vec::new();
        };

        // BEP 47 padding files are alignment, not content: a run of zeros so
        // the next real file starts on a piece boundary. Hybrid torrents carry
        // them by construction and the v2-only path inserts them, so they turn
        // up in perfectly ordinary torrents. Hidden unless someone has asked
        // to see them - nothing is ever downloaded for one either way.
        let show_padding = crate::core::configuration::Configuration::new(self.db.clone())
            .get_bool("ui.show_padding_files");

        metadata
            .file_infos
            .iter()
            .enumerate()
            .filter(|(_, fi)| show_padding || !fi.attrs.padding)
            .map(|(idx, fi)| {
                let progress_bytes = stats.file_progress.get(idx).copied().unwrap_or(0);
                FileEntry {
                    index: idx,
                    name: fi.relative_filename.to_string_lossy().into_owned(),
                    length: fi.len,
                    included: only_files
                        .as_ref()
                        .map(|of| of.contains(&idx))
                        .unwrap_or(true),
                    progress: if fi.len > 0 {
                        progress_bytes as f32 / fi.len as f32
                    } else {
                        1.0
                    },
                }
            })
            .collect()
    }

    /// Peer list for the Peers tab.
    pub fn peers(&self, hash: &str) -> Vec<PeerEntry> {
        let Ok(id) = librqbit::api::TorrentIdOrHash::parse(hash) else {
            return Vec::new();
        };

        let Ok(snapshot) = Api::new(self.rq(), None).api_peer_stats(id, Default::default()) else {
            return Vec::new();
        };

        // What each peer has announced, against the torrent's piece count -
        // the same figures the availability column sums.
        let have: HashMap<String, f32> = self
            .find(hash)
            .and_then(|h| {
                let total = total_pieces(&h);
                let live = h.live()?;
                (total > 0).then(|| {
                    live.per_peer_have_pieces()
                        .into_iter()
                        .map(|(addr, n)| (addr.to_string(), (n as f32 / total as f32).min(1.0)))
                        .collect()
                })
            })
            .unwrap_or_default();

        let mut peers: Vec<PeerEntry> = snapshot
            .peers
            .into_iter()
            .map(|(addr, stats)| PeerEntry {
                progress: have.get(&addr).copied().unwrap_or(0.0),
                addr,
                state: stats.state.to_string(),
                fetched_bytes: stats.counters.fetched_bytes,
                pieces: stats.counters.downloaded_and_checked_pieces,
                uploaded_bytes: stats.counters.uploaded_bytes,
                // librqbit keeps the kind's type private; its serde names
                // are the "tcp"/"utp"/"socks" wanted here.
                connection: serde_json::to_value(stats.conn_kind)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                client: stats.client_name.unwrap_or_default(),
            })
            .collect();

        peers.sort_by(|a, b| a.addr.cmp(&b.addr));
        peers
    }

    /// Rows for the Trackers tab: the DHT/LSD/PeX peer-discovery sources, then
    /// the torrent's trackers grouped into announce tiers, each joined with the
    /// latest announce stats (seeds/leeches/next-announce/fails) that the
    /// vendored tracker-comms records (see PATCHES.md). Paused torrents report
    /// "Paused" and drop their (now stale) live counts.
    pub fn tracker_rows(
        &self,
        hash: &str,
        tr: &crate::ui::translator::Translator,
    ) -> Vec<TrackerRow> {
        let Some(handle) = self.find(hash) else {
            return Vec::new();
        };
        let paused = matches!(handle.stats().state, TorrentStatsState::Paused);
        let info_hash = handle.info_hash();
        let rq = self.rq();

        let mut rows = Vec::new();

        // Connected peers grouped by what found them (patch 0019). A paused
        // torrent has no live state and therefore no counts, which is right:
        // the numbers describe connections, and it has none.
        let total_pieces = total_pieces(&handle);
        let by_source = match handle.live() {
            Some(live) if total_pieces > 0 => live.peer_counts_by_source(total_pieces),
            _ => Vec::new(),
        };
        // (seeds, leeches) for one source, or None when nothing is connected
        // through it.
        let counts = |want: librqbit::PeerSource| {
            by_source
                .iter()
                .find(|(source, _, _)| *source == want)
                .map(|(_, connected, seeds)| (*seeds, connected.saturating_sub(*seeds)))
        };

        // Peer-discovery sources.
        let dht_status = if paused {
            tr.i18n("tracker_paused")
        } else {
            match rq.get_dht() {
                Some(dht) => tr.i18n1(
                    "tracker_dht_working",
                    &dht.stats().routing_table_size.to_string(),
                ),
                None => tr.i18n("tracker_disabled"),
            }
        };
        rows.push(TrackerRow::source("DHT", dht_status, counts(librqbit::PeerSource::Dht)));
        // LSD and PeX have no live figure to show, only their switch.
        let cfg = Configuration::new(self.db.clone());
        let switch_status = |key: &str| {
            tr.i18n(if paused {
                "tracker_paused"
            } else if cfg.get_bool(key) {
                "tracker_enabled"
            } else {
                "tracker_disabled"
            })
        };
        rows.push(TrackerRow::source(
            "LSD",
            switch_status("libtorrent.enable_lsd"),
            counts(librqbit::PeerSource::Lsd),
        ));
        rows.push(TrackerRow::source(
            "PeX",
            switch_status("libtorrent.enable_pex"),
            counts(librqbit::PeerSource::Pex),
        ));

        let stats: std::collections::HashMap<String, librqbit::TrackerStat> =
            rq.tracker_stats_snapshot(info_hash).into_iter().collect();

        let tiers = self.engine_tiers(&handle);

        // One tracker row, from whichever swarm's stats were handed in.
        // Lifted out of the tier loop because the v2 pass below builds the
        // same row from a different stats map.
        let tracker_row = |label: String, s: Option<&librqbit::TrackerStat>| -> TrackerRow {
            let fails = s.map(|s| s.fails).unwrap_or(0);
            if paused {
                return TrackerRow {
                    label,
                    status: tr.i18n("tracker_paused"),
                    fails,
                    ..Default::default()
                };
            }
            TrackerRow {
                label,
                // Engine emits the literal "Working" (translate it);
                // error strings pass through as-is.
                status: s
                    .map(|s| s.status.clone())
                    .filter(|s| !s.is_empty())
                    .map(|st| {
                        if st == "Working" {
                            tr.i18n("tracker_working")
                        } else {
                            st
                        }
                    })
                    .unwrap_or_else(|| tr.i18n("tracker_updating")),
                seeders: s.and_then(|s| s.seeders),
                leechers: s.and_then(|s| s.leechers),
                fails,
                next_announce: s.and_then(|s| s.next_announce),
                ..Default::default()
            }
        };

        for (i, tier) in tiers.iter().enumerate() {
            rows.push(TrackerRow::tier(format!("Tier #{i}")));
            for url in tier {
                rows.push(tracker_row(url.to_string(), stats.get(url)));
            }
        }

        // A hybrid announces to the same trackers twice, once per info hash,
        // and the engine files each announce under the hash it was made with
        // (`make_peer_rx` keys the stats map by the hash it is given). The
        // loop above asks only for the primary, so the v2 announce was
        // happening, finding peers, and going unreported - which is what made
        // the Trackers tab look like a hybrid only had a v1 swarm.
        //
        // Its own rows rather than added to the v1 figures: these are two
        // different swarms, and a client that speaks both announces to both,
        // so summing them would count it twice. The label is a protocol name,
        // left untranslated like the DHT/LSD/PeX rows above it.
        if let Some(secondary) = handle.secondary_info_hash() {
            let v2: std::collections::HashMap<String, librqbit::TrackerStat> =
                rq.tracker_stats_snapshot(secondary).into_iter().collect();
            if !v2.is_empty() {
                rows.push(TrackerRow::tier("BitTorrent v2".to_string()));
                let mut urls: Vec<&String> = v2.keys().collect();
                urls.sort();
                for url in urls {
                    rows.push(tracker_row(url.clone(), v2.get(url)));
                }
            }
        }

        rows
    }

    /// Fold `total` pieces into at most `columns` fill levels, 0..=255.
    ///
    /// Separate from `piece_map` because this is the half that can be wrong in a
    /// way nothing visible catches: an off-by-one in the range arithmetic drops
    /// the last piece, or double-counts one, and the bar still looks plausible.
    /// With fewer pieces than columns every piece gets exactly one column.
    fn fold_pieces(total: usize, columns: usize, have: impl Fn(usize) -> bool) -> Vec<u8> {
        let columns = columns.min(total);
        if columns == 0 {
            return Vec::new();
        }
        (0..columns)
            .map(|i| {
                // Proportional split, so the columns tile [0, total) exactly:
                // each starts where the previous ended, and the last ends at
                // `total` however the division rounds.
                let start = i * total / columns;
                let end = (i + 1) * total / columns;
                let run = start..end.max(start + 1);
                let len = run.len();
                let held = run.filter(|&i| have(i)).count();
                (held * 255 / len) as u8
            })
            .collect()
    }

    /// How much of each column of the pieces bar is downloaded, 0..=255.
    ///
    /// The Overview's bar is a MAP, not a progress bar: column *i* covers a
    /// contiguous run of pieces and is filled by the fraction of that run we
    /// hold, so a torrent downloading out of order looks like what it is.
    /// `columns` is the width the bar has on screen, so when a torrent has
    /// fewer pieces than that every piece gets its own column and nothing is
    /// aggregated - which is the case the "exact amount of pieces" wording
    /// cares about.
    ///
    /// Empty when there is no chunk tracker yet: a magnet has no piece count
    /// until its metadata arrives, and drawing zero pieces as "none held"
    /// would show a stripe of empty for a torrent that is merely unopened.
    pub fn piece_map(&self, hash: &str, columns: usize) -> PieceMap {
        if columns == 0 {
            return PieceMap::default();
        }
        let Some(handle) = self.find(hash) else {
            return PieceMap::default();
        };
        // Taken before the chunk-tracker lock and used inside it, so both
        // layers describe the same moment rather than one a tick older.
        let inflight: std::collections::HashSet<u32> = handle
            .live()
            .map(|l| l.inflight_piece_indices().into_iter().collect())
            .unwrap_or_default();
        // Reads under the torrent's lock, and works while paused as well as
        // live - a paused torrent still has a map worth looking at.
        handle
            .with_chunk_tracker(|ct| {
                let total = ct.get_lengths().total_pieces() as usize;
                if total == 0 {
                    return PieceMap::default();
                }
                // `as_slice` is padded out to a byte boundary; the bits past
                // `total` are not pieces and must not be counted.
                let bits = &ct.get_have_pieces().as_slice()[..total];
                PieceMap {
                    have: Self::fold_pieces(total, columns, |i| bits[i]),
                    inflight: Self::fold_pieces(total, columns, |i| {
                        inflight.contains(&(i as u32))
                    }),
                }
            })
            .unwrap_or_default()
    }

    /// Magnet URI for a torrent (used by the copy-magnet context menu item).
    pub fn magnet_uri(&self, hash: &str, name: &str) -> String {
        // A v2-only torrent is driven by its truncated v2 hash, and as a
        // `btih` that names a v1 torrent that does not exist: whoever opens
        // the link checks the metadata against SHA-1 and never accepts it.
        // BEP 52 spells a v2 link with the whole SHA-256 hash.
        let hashes = self
            .find(hash)
            .and_then(|h| h.with_metadata(|m| metainfo::info_hashes(&m.info_bytes)).ok());
        let xt = match hashes {
            Some((None, Some(v2))) => format!("btmh:1220{v2}"),
            _ => format!("btih:{hash}"),
        };
        format!(
            "magnet:?xt=urn:{xt}&dn={}",
            crate::core::utils::percent_encode(name.as_bytes(), false)
        )
    }

    /// Shut the session down, flushing fast-resume state first.
    ///
    /// Must run before the process exits: without it every torrent re-hashes
    /// its data on the next start, which is what an unclean exit costs.
    pub fn stop(&self) {
        // librqbit's stop() pauses every torrent and PERSISTS that pause, so
        // a restored session would come back fully paused. Remember which
        // torrents were actually running so the next startup can resume them.
        let running = running_hashes(&self.rq());
        Configuration::new(self.db.clone()).set_persistent("session.running", &running.join(","));

        // Before the engine stops, while its counters still hold this
        // session's uploads. Nothing wrote them on the way out, so whatever
        // the list had not yet flushed - all of it, for a torrent that moved
        // under a megabyte, or for a headless run - was gone on every restart.
        flush_uploads(&self.rq(), &self.meta, &self.db);

        self.rt.block_on(self.rq().stop());
    }
}

/// Hashes of all torrents that are not paused.
fn running_hashes(rq: &RqbitSession) -> Vec<String> {
    rq.with_torrents(|torrents| {
        torrents
            .filter(|(_, h)| !matches!(h.stats().state, TorrentStatsState::Paused))
            .map(|(_, h)| h.info_hash().as_string())
            .collect()
    })
}

/// Pause every torrent that is not already paused, and say how many that was.
/// A failure to pause one is not worth stopping the rest for.
async fn pause_running(rq: &Arc<RqbitSession>) -> usize {
    let running: Vec<Arc<ManagedTorrent>> = rq.with_torrents(|torrents| {
        torrents
            .filter(|(_, h)| !matches!(h.stats().state, TorrentStatsState::Paused))
            .map(|(_, h)| h.clone())
            .collect()
    });
    for handle in &running {
        let _ = rq.pause(handle).await;
    }
    running.len()
}

/// Unpause the given torrents once they reappear from session persistence
/// (the restore happens shortly after the session is created).
async fn resume_after_restore(rq: Arc<RqbitSession>, hashes: Vec<String>) {
    let mut remaining: std::collections::HashSet<String> = hashes.into_iter().collect();

    for _ in 0..20 {
        if remaining.is_empty() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        let found: Vec<(String, Arc<ManagedTorrent>)> = remaining
            .iter()
            .filter_map(|hash| {
                librqbit::api::TorrentIdOrHash::parse(hash)
                    .ok()
                    .and_then(|id| rq.get(id))
                    .map(|handle| (hash.clone(), handle))
            })
            .collect();

        for (hash, handle) in found {
            if let Err(err) = rq.unpause(&handle).await {
                tracing::debug!("could not resume restored torrent {hash}: {err:#}");
            }
            remaining.remove(&hash);
        }
    }
}

pub enum AddTorrentSource {
    TorrentFileBytes(Vec<u8>),
    MagnetUri(String),
}

#[cfg(test)]
mod layout_tests {
    //! Which folder a torrent's files are written to.
    //!
    //! The rule every client follows: a torrent holding ONE file writes that
    //! file straight into the chosen folder, and a torrent holding several
    //! wraps them in a directory named after the torrent. Getting it wrong is
    //! not subtle - it either scatters a season of episodes across the save
    //! path or buries a single file one level too deep - but nothing fails
    //! loudly, so it stays wrong until somebody opens the folder.
    //!
    //! `list_only` stops right after the folder is decided, so these ask the
    //! engine the question directly rather than downloading anything.

    use crate::bittorrent::scratch_dir;
    use crate::bittorrent::torrent_create::{CreateInput, TorrentVersion, build};
    use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse};
    use std::path::{Path, PathBuf};

    fn torrent_of(source: &Path) -> Vec<u8> {
        torrent_as(source, TorrentVersion::V1)
    }

    fn torrent_as(source: &Path, version: TorrentVersion) -> Vec<u8> {
        build(&CreateInput {
            source: source.to_path_buf(),
            trackers: vec![],
            comment: String::new(),
            private: false,
            piece_length: Some(65_536),
            version,
        })
        .unwrap()
    }

    /// Where would this torrent be written, if added to `into` the way a fresh
    /// add does it?
    async fn folder_for(bytes: Vec<u8>, into: &Path, subfolder: bool) -> PathBuf {
        let session = librqbit::Session::new_with_opts(
            std::env::temp_dir(),
            librqbit::SessionOptions {
                dht: None,
                listen: None,
                disable_trackers: true,
                persistence: None,
                // As the app's session has it, so v2-only torrents parse.
                torrent_bytes_hook: Some(std::sync::Arc::new(|bytes, opts| {
                    crate::bittorrent::v2::apply(bytes, opts).map_err(anyhow::Error::msg)
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let response = session
            .add_torrent(
                AddTorrent::from_bytes(bytes),
                Some(AddTorrentOptions {
                    list_only: true,
                    output_folder: Some(into.display().to_string()),
                    output_folder_subfolder: subfolder,
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        session.stop().await;

        match response {
            AddTorrentResponse::ListOnly(r) => r.output_folder,
            _ => panic!("list_only did not list"),
        }
    }

    /// One file lands in the chosen folder as itself, with no directory of its
    /// own wrapped around it.
    #[tokio::test]
    async fn a_single_file_torrent_is_written_straight_into_the_folder() {
        let dir = scratch_dir("layout-single");
        let file = dir.join("holiday.mkv");
        std::fs::write(&file, vec![7u8; 300_000]).unwrap();

        let into = dir.join("downloads");
        assert_eq!(
            folder_for(torrent_of(&file), &into, true).await,
            into,
            "a single-file torrent must not be given a folder of its own"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Several files are wrapped in a directory named after the torrent.
    #[tokio::test]
    async fn a_multi_file_torrent_is_wrapped_in_a_directory_named_after_it() {
        let dir = scratch_dir("layout-multi");
        let src = dir.join("Season 1");
        std::fs::create_dir_all(src.join("extras")).unwrap();
        std::fs::write(src.join("e01.mkv"), vec![1u8; 200_000]).unwrap();
        std::fs::write(src.join("extras").join("notes.txt"), vec![2u8; 4_000]).unwrap();

        let into = dir.join("downloads");
        assert_eq!(
            folder_for(torrent_of(&src), &into, true).await,
            into.join("Season 1"),
            "a multi-file torrent must land inside a folder named after it"
        );

        // Pointed AT that directory - because the user picked it, or because
        // the torrent is being re-added after this already happened once - the
        // name is not appended a second time.
        let already = into.join("Season 1");
        assert_eq!(
            folder_for(torrent_of(&src), &already, true).await,
            already,
            "a folder already named after the torrent was nested inside itself"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A folder with one file in it makes a v1 or hybrid torrent in the
    /// multi-file form, which names a directory: every other client writes
    /// `Album/track.flac` (patch 0036). Before, one file meant no directory
    /// whatever the form, so the data landed beside where other clients put
    /// it. A v2-only torrent has no form, only its file tree, and one file at
    /// its root is a single-file torrent - libtorrent's reading, which
    /// qBittorrent users' data is laid out by - so that one stays flat.
    ///
    /// And for each, "create and seed" finds the data it was made from:
    /// `seed_from` plus the engine's folder rule land on the source file. A
    /// one-file folder used to be looked for beside itself and downloaded
    /// again.
    #[tokio::test]
    async fn a_folder_with_one_file_keeps_its_folder() {
        use crate::bittorrent::torrent_create::seed_from;
        let dir = scratch_dir("layout-one-in-folder");
        let src = dir.join("Album");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("track.flac"), vec![3u8; 150_000]).unwrap();
        let alone = dir.join("single.mkv");
        std::fs::write(&alone, vec![4u8; 150_000]).unwrap();

        let into = dir.join("downloads");
        for version in [TorrentVersion::V1, TorrentVersion::V2, TorrentVersion::Hybrid] {
            let folder = torrent_as(&src, version);
            let file = torrent_as(&alone, version);
            let flat = version == TorrentVersion::V2;
            assert_eq!(
                folder_for(folder.clone(), &into, true).await,
                if flat { into.clone() } else { into.join("Album") },
                "{version:?}: a folder holding one file"
            );
            assert_eq!(
                folder_for(file.clone(), &into, true).await,
                into,
                "{version:?}: a single file was given a folder of its own"
            );

            let seeds = folder_for(folder.clone(), &seed_from(&src, &folder).unwrap(), true).await;
            assert!(seeds.join("track.flac").is_file(), "{version:?}: create-and-seed looks in {seeds:?}");
            let seeds = folder_for(file.clone(), &seed_from(&alone, &file).unwrap(), true).await;
            assert!(seeds.join("single.mkv").is_file(), "{version:?}: create-and-seed looks in {seeds:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every other add in this file is a re-add pointing at data that already
    /// exists, and those must keep using the folder they were handed.
    #[tokio::test]
    async fn without_the_flag_the_folder_is_used_verbatim() {
        let dir = scratch_dir("layout-verbatim");
        let src = dir.join("Season 2");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("e01.mkv"), vec![1u8; 200_000]).unwrap();
        std::fs::write(src.join("e02.mkv"), vec![2u8; 200_000]).unwrap();

        let into = dir.join("downloads");
        assert_eq!(folder_for(torrent_of(&src), &into, false).await, into);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn dht_bootstrap_nodes_come_from_the_environment_value() {
        use super::dht_bootstrap;
        // Unset or empty: librqbit's routers, and ours after them.
        let public = dht_bootstrap(None);
        assert_eq!(public[..librqbit::dht::DHT_BOOTSTRAP.len()], *librqbit::dht::DHT_BOOTSTRAP);
        assert!(public.iter().any(|n| n == "dht.gbitt.info:6881"), "{public:?}");
        assert_eq!(dht_bootstrap(Some(" , ")), public);
        // Set: only what it names.
        assert_eq!(
            dht_bootstrap(Some("10.0.0.2:6881, node.lan:6881,")),
            vec!["10.0.0.2:6881".to_string(), "node.lan:6881".to_string()]
        );
    }

    #[test]
    fn only_a_single_path_component_is_a_plain_name() {
        use super::is_plain_name;
        for ok in ["Movie (2024)", "a.b", "...x", "名前"] {
            assert!(is_plain_name(ok), "{ok}");
        }
        for bad in ["", ".", "..", "../x", "a/b", "a\\b", "/abs", "a\0b"] {
            assert!(!is_plain_name(bad), "{bad:?}");
        }
        // A drive, where there are drives; elsewhere just a name.
        assert_eq!(is_plain_name("C:"), cfg!(not(windows)));
    }

    /// The stats poll can see a torrent before its add is recorded - the
    /// engine answers first - and makes an entry for it. The add's record
    /// still wins: its label, its place at the top, its file priorities.
    /// Seen on a slow Windows VM as a plugin's label going missing.
    #[test]
    fn an_add_recorded_after_the_poll_keeps_its_label() {
        use super::{AddParams, AddTorrentSource, Database, Session, TorrentMeta};
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};
        let db = Arc::new(Database::open_in_memory().unwrap());
        db.migrate().unwrap();
        db.with(|c| c.execute("insert into label (id, name, color, color_enabled, save_path, save_path_enabled, apply_filter, apply_filter_enabled) values (3, 'Feeds', '', 0, '', 0, '', 0)", [])).unwrap();
        let now = chrono::Local::now();
        let meta = Arc::new(Mutex::new(HashMap::from([
            (String::from("old"), TorrentMeta { added_on: now, ..Default::default() }),
            (String::from("new"), TorrentMeta { placeholder: true, uploaded_total: 5, added_on: now, queue_position: 1, ..Default::default() }),
        ])));
        let src = AddTorrentSource::TorrentFileBytes(Vec::new());
        let params = AddParams {
            label_id: Some(3),
            top_of_queue: true,
            file_priorities: HashMap::from([(0, 0)]),
            ..Default::default()
        };
        Session::on_torrent_added(&db, &meta, "new", &src, &params);
        {
            let m = meta.lock().unwrap();
            assert_eq!((m["new"].label_id, m["new"].queue_position, m["new"].placeholder), (Some(3), 0, false));
            assert_eq!(m["new"].uploaded_total, 5, "what the poll counted is kept");
            assert_eq!(m["old"].queue_position, 1);
        }
        let skipped: i64 = db
            .with(|c| c.query_row("select count(*) from torrent_file_priority where info_hash = 'new'", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(skipped, 1, "the add's file priorities were dropped");

        // Recorded again - a magnet's metadata landing - it is no longer new.
        let again = AddParams { label_id: Some(9), ..Default::default() };
        Session::on_torrent_added(&db, &meta, "new", &src, &again);
        assert_eq!(meta.lock().unwrap()["new"].label_id, Some(3));
    }

    /// "Add to top of queue" puts a new torrent at 0 and moves everyone else
    /// down one, in memory and in the database alike; a row that already
    /// exists - a magnet recorded again when its metadata lands - stays put.
    #[test]
    fn a_torrent_added_to_the_top_goes_first() {
        use super::{AddParams, AddTorrentSource, Database, Session};
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};
        let db = Arc::new(Database::open_in_memory().unwrap());
        db.migrate().unwrap();
        let meta = Arc::new(Mutex::new(HashMap::new()));
        let src = AddTorrentSource::MagnetUri(String::from("magnet:?xt=urn:btih:00"));
        let add = |hash: &str, top: bool| {
            let params = AddParams { top_of_queue: top, ..Default::default() };
            Session::on_torrent_added(&db, &meta, hash, &src, &params);
        };
        add("a", false);
        add("b", false);
        add("c", true);
        add("b", true); // already there: not moved

        let order = |m: &HashMap<String, TorrentMeta>| {
            let mut v: Vec<(&String, i64)> = m.iter().map(|(h, t)| (h, t.queue_position)).collect();
            v.sort_by_key(|(_, p)| *p);
            v.into_iter().map(|(h, _)| h.clone()).collect::<Vec<_>>()
        };
        assert_eq!(order(&meta.lock().unwrap()), ["c", "a", "b"]);
        let stored: Vec<String> = db
            .with(|conn| {
                let mut st = conn.prepare("select info_hash from torrent order by queue_position")?;
                st.query_map([], |r| r.get(0))?.collect()
            })
            .unwrap();
        assert_eq!(stored, ["c", "a", "b"]);
    }

    use super::{QueueMove, TorrentMeta, accumulate_uploaded, queue_target, share_reading};
    use crate::bittorrent::limits::{ShareAction, ShareLimits};

    /// A finished torrent as `load_torrent_meta` leaves it: the stored total
    /// loaded, and the watermark at zero because this session has seen nothing.
    fn stored(uploaded_total: i64) -> TorrentMeta {
        TorrentMeta {
            completed_on: Some(chrono::Local::now()),
            uploaded_total,
            flushed_uploaded: uploaded_total,
            added_on: chrono::Local::now(),
            ..Default::default()
        }
    }

    const RATIO_2: ShareLimits = ShareLimits {
        ratio: Some(2.0),
        seed_minutes: None,
        action: ShareAction::Pause,
    };

    /// The reported bug: a torrent at 3.9 all-time, freshly launched, so the
    /// engine's own counter is zero. The guard read that counter and saw 0.0,
    /// so a 2.0 limit never fired while the ratio column showed 3.9.
    #[test]
    fn the_guard_measures_the_all_time_ratio_not_this_session() {
        const SIZE: u64 = 1_000;
        let mut meta = stored(3_900);

        let (ratio, completed_on) = share_reading(Some(&mut meta), 0, SIZE);
        assert_eq!(ratio, 3.9, "the guard measured only this session");
        assert!(completed_on.is_some());
        assert!(RATIO_2.reached(ratio, 0), "a 2.0 limit let a 3.9 torrent seed on");

        // Below the limit all-time stays below it, however the session went.
        let mut meta = stored(1_500);
        let (ratio, _) = share_reading(Some(&mut meta), 400, SIZE);
        assert_eq!(ratio, 1.9);
        assert!(!RATIO_2.reached(ratio, 0));
    }

    /// The guard and `torrents()` both fold the live counter into the same
    /// meta. Reading the same counter twice must not count it twice, or the
    /// guard would stop torrents early.
    #[test]
    fn the_guard_reading_twice_does_not_double_count() {
        let mut meta = stored(1_000);
        let (first, _) = share_reading(Some(&mut meta), 500, 1_000);
        let (again, _) = share_reading(Some(&mut meta), 500, 1_000);
        assert_eq!((first, again), (1.5, 1.5));
        assert_eq!(meta.uploaded_total, 1_500);
    }

    /// Nothing downloaded means no ratio rather than a division by zero.
    #[test]
    fn the_guard_reads_no_progress_as_ratio_zero() {
        let mut meta = stored(5_000);
        assert_eq!(share_reading(Some(&mut meta), 0, 0).0, 0.0);
    }

    /// Ordinary progress: the engine's counter climbs, and the difference is
    /// what gets added.
    #[test]
    fn a_climbing_counter_adds_only_the_difference() {
        let (total, seen) = accumulate_uploaded(0, 0, 100);
        assert_eq!((total, seen), (100, 100));
        let (total, seen) = accumulate_uploaded(total, seen, 250);
        assert_eq!((total, seen), (250, 250), "the 100 must not be counted twice");
        let (total, seen) = accumulate_uploaded(total, seen, 250);
        assert_eq!((total, seen), (250, 250), "an idle tick adds nothing");
    }

    /// The bug this exists for. `apply_settings` rebuilds the engine, so the
    /// counter restarts at zero; the total must carry across rather than being
    /// walked backwards by a negative delta.
    #[test]
    fn a_rebuilt_engine_does_not_lose_the_total() {
        let (total, seen) = accumulate_uploaded(0, 0, 900);
        assert_eq!(total, 900);

        // Settings changed: new session, counter back to zero.
        let (total, seen) = accumulate_uploaded(total, seen, 0);
        assert_eq!((total, seen), (900, 0), "the total was reset");

        // And it keeps counting from there.
        let (total, _) = accumulate_uploaded(total, seen, 40);
        assert_eq!(total, 940);
    }

    /// A rebuild that is not noticed until the new session has already sent
    /// something: the live figure is that session's whole contribution, so all
    /// of it is added rather than a difference against a stale watermark.
    #[test]
    fn a_reset_seen_late_still_counts_what_the_new_session_sent() {
        let (total, seen) = accumulate_uploaded(1_000, 1_000, 1_000);
        assert_eq!(total, 1_000);
        let (total, seen) = accumulate_uploaded(total, seen, 30);
        assert_eq!((total, seen), (1_030, 30));
    }

    /// Loading a stored total on startup: the watermark begins at zero, so the
    /// first tick adds the running session's figure on top of what was stored.
    #[test]
    fn a_stored_total_is_the_floor_after_a_restart() {
        // 5_000 came out of the database; the engine is freshly started.
        let (total, seen) = accumulate_uploaded(5_000, 0, 0);
        assert_eq!((total, seen), (5_000, 0));
        let (total, _) = accumulate_uploaded(total, seen, 120);
        assert_eq!(total, 5_120);
    }

    use super::{PRIORITY_HIGH, PRIORITY_MAX, PRIORITY_NORMAL, PRIORITY_SKIP, priority_order};
    use std::collections::HashMap;

    /// Nothing prioritised must come out exactly as it went in.
    ///
    /// Upstream sorts by filename here. Once this function is supplying the
    /// order, a torrent nobody has touched has to keep its own file order
    /// rather than being quietly resorted.
    #[test]
    fn an_untouched_torrent_keeps_its_file_order() {
        assert_eq!(priority_order(4, &HashMap::new()), vec![0, 1, 2, 3]);
    }

    /// Higher levels first; equal levels keep their original order.
    #[test]
    fn higher_priority_files_come_first() {
        let mut stored = HashMap::new();
        stored.insert(3, PRIORITY_MAX);
        stored.insert(1, PRIORITY_HIGH);
        assert_eq!(priority_order(5, &stored), vec![3, 1, 0, 2, 4]);
    }

    /// A skipped file stays on the list. It has been taken out of `only_files`
    /// already, and leaving it off here would just make the engine invent a
    /// place for it.
    #[test]
    fn skipped_files_are_still_ordered_last() {
        let mut stored = HashMap::new();
        stored.insert(0, PRIORITY_SKIP);
        stored.insert(2, PRIORITY_MAX);

        let order = priority_order(3, &stored);
        assert_eq!(order, vec![2, 1, 0]);
        assert_eq!(order.len(), 3, "a file went missing from the ordering");
    }

    /// A torrent gets its file ordering back every time it goes live.
    #[test]
    fn a_torrent_counts_as_started_each_time_it_goes_live() {
        let mut starts = super::LiveStarts::default();
        let first = std::sync::Arc::new(0u8);
        assert!(starts.started("a", Some(&first)), "the first sight of a live torrent");
        assert!(!starts.started("a", Some(&first)), "the same live state, a tick later");

        // Paused, then resumed: a new state.
        assert!(!starts.started("a", None), "a paused torrent has not started");
        let resumed = std::sync::Arc::new(0u8);
        assert!(starts.started("a", Some(&resumed)), "resumed after a pause");

        // Paused and resumed between two ticks - a reannounce - is never seen
        // paused, and is still a start.
        let reannounced = std::sync::Arc::new(0u8);
        assert!(starts.started("a", Some(&reannounced)), "restarted between ticks");

        // Each torrent is its own.
        assert!(starts.started("b", Some(&reannounced)), "another torrent");
        assert!(!starts.started("a", Some(&reannounced)));
    }

    /// Every file appears exactly once, whatever the levels - the picker walks
    /// this list assuming it is a complete permutation.
    #[test]
    fn the_ordering_is_always_a_permutation() {
        let mut stored = HashMap::new();
        stored.insert(0, PRIORITY_MAX);
        stored.insert(1, PRIORITY_SKIP);
        stored.insert(2, PRIORITY_NORMAL);
        // An index past the end of the torrent, which a stale row could be.
        stored.insert(99, PRIORITY_MAX);

        let mut order = priority_order(4, &stored);
        order.sort_unstable();
        assert_eq!(order, vec![0, 1, 2, 3]);
    }

    /// Reordering saturates at both ends and never wraps.
    #[test]
    fn moving_within_the_queue_stops_at_the_ends() {
        // A five-row queue, moving the middle row.
        assert_eq!(queue_target(2, 5, QueueMove::Top), 0);
        assert_eq!(queue_target(2, 5, QueueMove::Up), 1);
        assert_eq!(queue_target(2, 5, QueueMove::Down), 3);
        assert_eq!(queue_target(2, 5, QueueMove::Bottom), 4);

        // At the top, up is a no-op rather than an underflow.
        assert_eq!(queue_target(0, 5, QueueMove::Up), 0);
        assert_eq!(queue_target(0, 5, QueueMove::Top), 0);

        // At the bottom, down stays put rather than wrapping to the top.
        assert_eq!(queue_target(4, 5, QueueMove::Down), 4);
        assert_eq!(queue_target(4, 5, QueueMove::Bottom), 4);
    }

    /// One row, and none at all: neither may panic on the subtraction.
    #[test]
    fn a_short_queue_has_nowhere_to_move() {
        for to in [QueueMove::Top, QueueMove::Up, QueueMove::Down, QueueMove::Bottom] {
            assert_eq!(queue_target(0, 1, to), 0, "{to:?} in a one-row queue");
            assert_eq!(queue_target(0, 0, to), 0, "{to:?} in an empty queue");
        }
    }

    /// Adding several torrents at once must add all of them.
    ///
    /// `add_torrent` spawns one task per call, so a batch fires N concurrent
    /// adds at librqbit. This drives that exact shape against a real session:
    /// if concurrent adds drop torrents, the batch Add dialog silently adds a
    /// subset and there is nothing in the log to say so.
    #[test]
    fn concurrent_adds_all_land() {
        use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse};

        let dir = std::env::temp_dir().join(format!("nt-concurrent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Distinct names give distinct info hashes, which is the whole point.
        let torrents: Vec<Vec<u8>> = (0..5).map(single_file_torrent).collect();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let added = rt.block_on(async {
            // Persistence ON. This is the whole point of the test: the
            // non-persistent path hands out ids with an atomic fetch_add and
            // never had the bug, so `persistence: None` passed happily while
            // real batch adds collapsed into one. See patch 0006.
            let opts = librqbit::SessionOptions {
                dht: None,
                persistence: Some(librqbit::SessionPersistenceConfig::Json {
                    folder: Some(dir.join("state")),
                }),
                listen: None,
                ..Default::default()
            };
            let session = librqbit::Session::new_with_opts(dir.clone(), opts)
                .await
                .expect("session");

            // The shape add_torrent uses: one spawned task each, all at once.
            let mut handles = Vec::new();
            for bytes in torrents {
                let s = session.clone();
                let out = dir.clone();
                handles.push(tokio::spawn(async move {
                    let opts = AddTorrentOptions {
                        // paused:false and a shared output folder, exactly as
                        // the Add dialog sends them with "start immediately"
                        // ticked. paused:true took a different path inside
                        // librqbit and hid this.
                        paused: false,
                        output_folder: Some(out.to_string_lossy().into_owned()),
                        overwrite: true,
                        ..Default::default()
                    };
                    match s.add_torrent(AddTorrent::from_bytes(bytes), Some(opts)).await {
                        Ok(AddTorrentResponse::Added(..))
                        | Ok(AddTorrentResponse::AlreadyManaged(..)) => Ok(()),
                        Ok(AddTorrentResponse::ListOnly(_)) => Err("list only".to_string()),
                        Err(e) => Err(format!("{e:#}")),
                    }
                }));
            }

            let mut failures = Vec::new();
            for h in handles {
                if let Ok(Err(e)) = h.await {
                    failures.push(e);
                }
            }
            let count = session.with_torrents(|t| t.count());
            (count, failures)
        });

        let _ = std::fs::remove_dir_all(&dir);
        let (count, failures) = added;
        assert!(failures.is_empty(), "adds failed: {failures:?}");
        assert_eq!(count, 5, "only {count} of 5 concurrent adds landed");
    }

    /// A paused torrent must leave the disk alone.
    ///
    /// Restoring a session adds every torrent paused and resumes the ones that
    /// were running, so anything this path touches, it touches for the whole
    /// list on every start - including torrents whose data the user has since
    /// deleted or moved to another drive.
    #[test]
    fn a_paused_add_creates_no_files() {
        use librqbit::{AddTorrent, AddTorrentOptions};

        let dir = std::env::temp_dir().join(format!("nt-paused-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let bytes = single_file_torrent(0);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            let opts = librqbit::SessionOptions {
                dht: None,
                persistence: None,
                listen: None,
                ..Default::default()
            };
            let session = librqbit::Session::new_with_opts(dir.clone(), opts)
                .await
                .expect("session");
            let add = AddTorrentOptions {
                paused: true,
                output_folder: Some(dir.to_string_lossy().into_owned()),
                overwrite: true,
                ..Default::default()
            };
            session
                .add_torrent(AddTorrent::from_bytes(bytes), Some(add))
                .await
                .expect("add");
            // The initial check runs on a spawned task, so give it its turn.
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        });

        let created = dir.join("file-0.bin").exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            !created,
            "a paused torrent created its files - nothing should be written until it starts"
        );
    }

    /// ...and starting it must create them after all.
    ///
    /// The other half of the deferral: a torrent whose storage was never
    /// initialized has to initialize it when it starts, or it would run with no
    /// files to write into.
    #[test]
    fn starting_a_paused_torrent_creates_its_files() {
        use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse};

        let dir = std::env::temp_dir().join(format!("nt-unpause-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let bytes = single_file_torrent(0);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let created = rt.block_on(async {
            let opts = librqbit::SessionOptions {
                dht: None,
                persistence: None,
                listen: None,
                ..Default::default()
            };
            let session = librqbit::Session::new_with_opts(dir.clone(), opts)
                .await
                .expect("session");
            let add = AddTorrentOptions {
                paused: true,
                output_folder: Some(dir.to_string_lossy().into_owned()),
                overwrite: true,
                ..Default::default()
            };
            let handle = match session
                .add_torrent(AddTorrent::from_bytes(bytes), Some(add))
                .await
                .expect("add")
            {
                AddTorrentResponse::Added(_, h) => h,
                _ => panic!("the torrent was not added"),
            };
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            assert!(
                !dir.join("file-0.bin").exists(),
                "the file was created while still paused"
            );

            session.unpause(&handle).await.expect("unpause");
            // Initialization and the check it skipped both run on a spawned
            // task, so give them their turn.
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            dir.join("file-0.bin").exists()
        });

        let _ = std::fs::remove_dir_all(&dir);
        assert!(created, "starting the torrent did not create its files");
    }

    /// Vendored patch 0021, per-file half: a file that is already complete when
    /// the torrent starts stops being held open for writing, and one that is
    /// still being downloaded does not.
    ///
    /// Windows only because the symptom is: a `GENERIC_WRITE` handle makes any
    /// other program's `dwShareMode = FILE_SHARE_READ` open fail with a sharing
    /// violation, which is what stopped people opening a finished download.
    /// Nothing is locked on unix, so there is nothing to observe there.
    #[cfg(windows)]
    #[test]
    fn a_complete_file_stops_being_held_open_for_writing() {
        use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse};
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_SHARE_READ: u32 = 0x0000_0001;

        let dir = std::env::temp_dir().join(format!("nt-perfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Two 4 KiB files, 4 KiB pieces, so neither piece straddles a file and
        // "file 0 is complete" is unambiguous.
        let payload0 = vec![b'A'; 4096];
        let payload1 = vec![b'B'; 4096];
        let bytes = two_file_torrent_bytes(&payload0, &payload1);

        // File 0 present and correct, file 1 absent, so the initial check finds
        // exactly one complete file. Straight into the output folder: the
        // containing-directory-named-after-the-torrent rule is patch 0020's
        // `output_folder_subfolder`, which is opt-in and not set here.
        std::fs::write(dir.join("a.bin"), &payload0).unwrap();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let opened = rt.block_on(async {
            let opts = librqbit::SessionOptions {
                dht: None,
                persistence: None,
                listen: None,
                ..Default::default()
            };
            let session = librqbit::Session::new_with_opts(dir.clone(), opts)
                .await
                .expect("session");
            let add = AddTorrentOptions {
                output_folder: Some(dir.to_string_lossy().into_owned()),
                overwrite: true,
                ..Default::default()
            };
            let _handle = match session
                .add_torrent(AddTorrent::from_bytes(bytes), Some(add))
                .await
                .expect("add")
            {
                AddTorrentResponse::Added(_, h) => h,
                _ => panic!("the torrent was not added"),
            };
            // The check and the transition to live both run on spawned tasks.
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;

            let probe = |name: &str| {
                std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(FILE_SHARE_READ)
                    .open(dir.join(name))
                    .is_ok()
            };
            (probe("a.bin"), probe("b.bin"))
        });

        let _ = std::fs::remove_dir_all(&dir);
        let (complete_openable, incomplete_openable) = opened;
        assert!(
            complete_openable,
            "a.bin is complete, so its write handle should have been released"
        );
        assert!(
            !incomplete_openable,
            "b.bin is still downloading, so it should still be held open for writing"
        );
    }

    /// A two-file torrent whose pieces are the real SHA-1 of the payloads, so
    /// librqbit's initial check agrees about which file is complete.
    fn two_file_torrent_bytes(a: &[u8], b: &[u8]) -> Vec<u8> {
        let piece = crate::bittorrent::torrent_create::sha1;
        let mut pieces = Vec::new();
        pieces.extend_from_slice(&piece(a));
        pieces.extend_from_slice(&piece(b));

        let mut out = Vec::new();
        out.extend_from_slice(b"d4:infod5:filesld6:lengthi");
        out.extend_from_slice(a.len().to_string().as_bytes());
        out.extend_from_slice(b"e4:pathl5:a.bineed6:lengthi");
        out.extend_from_slice(b.len().to_string().as_bytes());
        out.extend_from_slice(b"e4:pathl5:b.bineee4:name4:pair");
        out.extend_from_slice(b"12:piece lengthi4096e6:pieces");
        out.extend_from_slice(pieces.len().to_string().as_bytes());
        out.push(b':');
        out.extend_from_slice(&pieces);
        out.extend_from_slice(b"ee");
        out
    }

    /// A torrent whose path component carries a Windows drive prefix escapes
    /// the download folder when joined, because `PathBuf::push("C:")` throws
    /// away everything pushed before it. librqbit-core's validation does not
    /// catch it: `C:` is not "..", and contains neither separator.
    ///
    /// Writes were already safe - patch 0015 guards `safe_join`, which every
    /// filesystem operation goes through. Patch 0022 refuses the torrent
    /// outright, so `relative_filename` is safe for the readers OUTSIDE the
    /// storage layer too: the file list, the stream endpoint, and `file_path`
    /// below, which had no guard of its own. See
    /// `vendor/librqbit/PATCHES.md`.
    #[test]
    fn a_torrent_naming_a_drive_prefix_is_refused() {
        // The escape itself, first - so this test states what it is defending
        // against rather than only that an add failed.
        let joined = std::path::Path::new("D:/Downloads/t").join("C:");
        assert_eq!(
            joined,
            std::path::Path::new("C:"),
            "join() must be the hazard this test claims it is"
        );

        let err = add_one_file_torrent(&["C:", "evil.txt"]).expect_err("must be refused");
        assert!(
            err.contains("not a plain file name"),
            "refused for the right reason, got: {err}"
        );
    }

    /// The control. A whitelist that refused every nested path would make the
    /// test above pass and break every multi-folder torrent there is.
    #[test]
    fn an_ordinary_nested_torrent_still_adds() {
        add_one_file_torrent(&["Season 1", "subs", "en.srt"]).expect("an ordinary path");
    }

    /// Add a single-file torrent whose path is these components, and report
    /// whether librqbit took it.
    fn add_one_file_torrent(path: &[&str]) -> Result<(), String> {
        use librqbit::{AddTorrent, AddTorrentOptions};

        let payload = vec![b'x'; 64];
        let pieces = crate::bittorrent::torrent_create::sha1(&payload);

        // Bencode by hand: the helper above hardcodes its two file names, and
        // the whole point here is what the names are.
        let mut out = Vec::new();
        out.extend_from_slice(b"d4:infod5:filesld6:lengthi");
        out.extend_from_slice(payload.len().to_string().as_bytes());
        out.extend_from_slice(b"e4:pathl");
        for bit in path {
            out.extend_from_slice(bit.len().to_string().as_bytes());
            out.push(b':');
            out.extend_from_slice(bit.as_bytes());
        }
        out.extend_from_slice(b"eee4:name4:pack12:piece lengthi4096e6:pieces20:");
        out.extend_from_slice(&pieces);
        out.extend_from_slice(b"ee");

        let dir = std::env::temp_dir().join(format!(
            "nt-prefix-{}-{:p}",
            std::process::id(),
            path.as_ptr()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let result = rt.block_on(async {
            let opts = librqbit::SessionOptions {
                dht: None,
                persistence: None,
                listen: None,
                ..Default::default()
            };
            let session = librqbit::Session::new_with_opts(dir.clone(), opts)
                .await
                .expect("session");
            let add = AddTorrentOptions {
                // Listed only, so nothing is written either way - the refusal
                // happens while the metadata is being read, before that.
                list_only: true,
                output_folder: Some(dir.to_string_lossy().into_owned()),
                overwrite: true,
                ..Default::default()
            };
            let r = session
                .add_torrent(AddTorrent::from_bytes(out), Some(add))
                .await
                .map(|_| ())
                .map_err(|e| format!("{e:#}"));
            std::mem::forget(session);
            r
        });

        let _ = std::fs::remove_dir_all(&dir);
        result
    }

    /// The streaming read behind `/files/{index}/stream`: a byte range out of a
    /// torrent file, read on the session runtime and consumed from a
    /// current-thread one.
    ///
    /// The runtime split is the point. librqbit's `FileStream` reads through
    /// `spawner.block_in_place`, which becomes `tokio::task::block_in_place`
    /// because the session runtime is multi-threaded - and that panics if it is
    /// polled on a current-thread runtime, which is what every actix worker is.
    /// Consuming from `new_current_thread` here is the regression: if the reader
    /// is ever moved onto the caller's runtime this test panics instead of
    /// quietly working until someone streams in the real app.
    #[test]
    fn a_byte_range_streams_out_of_an_incomplete_torrent() {
        use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse};
        use tokio::io::{AsyncReadExt, AsyncSeekExt};

        let dir = std::env::temp_dir().join(format!("nt-stream-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Distinguishable bytes, so a wrong offset is visible rather than just
        // the wrong length: payload0[i] == i % 251.
        let payload0: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let payload1 = vec![b'B'; 4096];
        let bytes = two_file_torrent_bytes(&payload0, &payload1);
        std::fs::write(dir.join("a.bin"), &payload0).unwrap();

        // The session's runtime: multi-threaded, like the real one, so
        // block_in_place is enabled exactly as it is in production.
        let session_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let handle = session_rt.block_on(async {
            let opts = librqbit::SessionOptions {
                dht: None,
                persistence: None,
                listen: None,
                ..Default::default()
            };
            let session = librqbit::Session::new_with_opts(dir.clone(), opts)
                .await
                .expect("session");
            let add = AddTorrentOptions {
                output_folder: Some(dir.to_string_lossy().into_owned()),
                overwrite: true,
                ..Default::default()
            };
            let h = match session
                .add_torrent(AddTorrent::from_bytes(bytes), Some(add))
                .await
                .expect("add")
            {
                AddTorrentResponse::Added(_, h) => h,
                _ => panic!("the torrent was not added"),
            };
            // The check has to finish before file 0 reads as present.
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            // Keep the session alive for as long as the handle is used.
            std::mem::forget(session);
            h
        });

        // What Session::stream_file does: read on the session runtime, hand
        // bytes over a bounded channel.
        let (start, end) = (10u64, 99u64);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<std::io::Result<Vec<u8>>>(4);
        session_rt.spawn(async move {
            let mut stream = match handle.stream(0).await {
                Ok(s) => s,
                Err(e) => {
                    let _ = tx.send(Err(std::io::Error::other(format!("{e:#}")))).await;
                    return;
                }
            };
            if let Err(e) = stream.seek(std::io::SeekFrom::Start(start)).await {
                let _ = tx.send(Err(e)).await;
                return;
            }
            let mut remaining = end - start + 1;
            let mut buf = vec![0u8; 64 * 1024];
            while remaining > 0 {
                let want = remaining.min(buf.len() as u64) as usize;
                match stream.read(&mut buf[..want]).await {
                    Ok(0) => break,
                    Ok(n) => {
                        remaining -= n as u64;
                        if tx.send(Ok(buf[..n].to_vec())).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e)).await;
                        break;
                    }
                }
            }
        });

        // The web server's side: a current-thread runtime, as actix uses.
        let consumer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let got = consumer.block_on(async {
            let mut out = Vec::new();
            while let Some(chunk) = rx.recv().await {
                out.extend_from_slice(&chunk.expect("stream read failed"));
            }
            out
        });

        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got.len(), 90, "asked for bytes 10-99 inclusive");
        assert_eq!(
            got,
            payload0[10..100],
            "the range came back from the wrong offset"
        );
    }

    /// A single-file torrent whose name (and therefore info hash) varies with
    /// `n`, so a batch of them is a batch of genuinely different torrents.
    fn single_file_torrent(n: usize) -> Vec<u8> {
        let name = format!("file-{n}.bin");
        let mut out = Vec::new();
        out.extend_from_slice(b"d4:infod6:lengthi4096e4:name");
        out.extend_from_slice(name.len().to_string().as_bytes());
        out.push(b':');
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b"12:piece lengthi262144e6:pieces20:");
        out.extend_from_slice(&[0u8; 20]);
        out.extend_from_slice(b"ee");
        out
    }

    /// A 0-byte session.json used to make the app unstartable. It must be
    /// moved aside, a healthy one must be left strictly alone, and the
    /// .torrent files beside it must survive either way.
    #[test]
    fn corrupt_session_index_is_quarantined_not_deleted() {
        use super::quarantine_unreadable_session_index as quarantine;

        // std::env::temp_dir, not the tempfile crate: the other tests here do
        // the same and it is not worth a dependency.
        let dir = std::env::temp_dir().join(format!("nt-session-idx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.as_path();
        let index = p.join("session.json");
        let torrent = p.join("abc123.torrent");
        std::fs::write(&torrent, b"d4:infod4:name3:isoee").unwrap();

        // Nothing there at all: librqbit handles that, so do not interfere.
        quarantine(p);
        assert!(!index.exists());

        // The reported failure: an empty file.
        std::fs::write(&index, b"").unwrap();
        quarantine(p);
        assert!(!index.exists(), "empty index should be moved aside");
        let saved: Vec<_> = std::fs::read_dir(p)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("corrupt-"))
            .collect();
        assert_eq!(saved.len(), 1, "kept as evidence, not deleted");
        assert!(torrent.exists(), "torrent files must be untouched");

        // Truncated mid-write is the same class of failure.
        std::fs::write(&index, b"{\"torrents\":{\"1\":").unwrap();
        quarantine(p);
        assert!(!index.exists(), "unparseable index should be moved aside");

        // A healthy index must survive untouched - this runs on every start.
        let good = b"{\"torrents\":{}}";
        std::fs::write(&index, good).unwrap();
        quarantine(p);
        assert_eq!(std::fs::read(&index).unwrap(), good, "valid index kept");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The two ways this client names itself on the wire must agree on the
    /// version, and neither may panic on a version the project could actually
    /// reach. `-NT0200-` and `NanoTorrent 0.2.0` are the same identity in the
    /// peer id's encoding and BEP 10's.
    #[test]
    fn client_identifies_itself_consistently() {
        use super::azureus_peer_id;

        let id = azureus_peer_id("0.2.0");
        assert_eq!(&id.0[..8], b"-NT0200-", "0.2.0 peer id prefix");

        // One character per component from a 64-entry alphabet, so 10 is 'A'.
        assert_eq!(&azureus_peer_id("0.2.10").0[..8], b"-NT02A0-");
        assert_eq!(&azureus_peer_id("1.0.0").0[..8], b"-NT1000-");

        // Past the alphabet librqbit unwraps a None. Clamped, not panicking.
        assert_eq!(&azureus_peer_id("0.2.64").0[..8], b"-NT02-0-");
        azureus_peer_id("0.2.255");
        azureus_peer_id("not.a.version");

        // The BEP 10 string carries the same version the peer id encodes.
        let v = env!("CARGO_PKG_VERSION");
        assert_eq!(crate::buildinfo::client_id(), format!("NanoTorrent {v}"));
        assert_eq!(&azureus_peer_id(v).0[..3], b"-NT");
    }

    /// Queue scheduler decisions: lowest positions run, excess pauses,
    /// freed slots resume, limit <= 0 means unlimited, and active_limit caps
    /// the two sub-limits combined.
    #[test]
    fn queue_decisions() {
        use super::QueueKind::{Download, Seed};
        let d = |h: &str, pos: i64, running: bool| (h.to_string(), pos, Download, running);
        let s = |h: &str, pos: i64, running: bool| (h.to_string(), pos, Seed, running);
        // Unlimited total cap for the sub-limit-focused cases.
        let unl = 0;

        // Over the download limit: the highest positions pause.
        let (pause, resume) = super::decide_queue(
            unl,
            2,
            unl,
            vec![d("a", 0, true), d("b", 1, true), d("c", 2, true)],
        );
        assert_eq!(pause, vec!["c"]);
        assert!(resume.is_empty());

        // Freed slot: the lowest auto-paused position resumes.
        let (pause, resume) = super::decide_queue(
            unl,
            2,
            unl,
            vec![d("a", 0, true), d("b", 1, false), d("c", 2, false)],
        );
        assert!(pause.is_empty());
        assert_eq!(resume, vec!["b"]);

        // Position order beats insertion order.
        let (pause, resume) =
            super::decide_queue(unl, 1, unl, vec![d("high", 5, true), d("low", 1, false)]);
        assert_eq!(pause, vec!["high"]);
        assert_eq!(resume, vec!["low"]);

        // Unlimited resumes everything the scheduler paused.
        let (pause, resume) =
            super::decide_queue(unl, 0, unl, vec![d("a", 0, true), d("b", 1, false)]);
        assert!(pause.is_empty());
        assert_eq!(resume, vec!["b"]);

        // Downloads and seeds are capped independently: 1 dl + 1 seed run even
        // though there are two of each.
        let (pause, resume) = super::decide_queue(
            unl,
            1,
            1,
            vec![
                d("d0", 0, true),
                d("d1", 1, true),
                s("s0", 2, true),
                s("s1", 3, true),
            ],
        );
        assert_eq!(pause, vec!["d1", "s1"]);
        assert!(resume.is_empty());

        // active_limit caps the total across both kinds: sub-limits would allow
        // 2 dl + 2 seed = 4, but active_limit=2 keeps only the two lowest
        // positions running regardless of kind.
        let (pause, resume) = super::decide_queue(
            2,
            5,
            5,
            vec![
                d("d0", 0, true),
                s("s0", 1, true),
                d("d1", 2, true),
                s("s1", 3, true),
            ],
        );
        assert_eq!(pause, vec!["d1", "s1"]);
        assert!(resume.is_empty());
    }

    /// UPnP follows its switch, defaults on (what every earlier build did),
    /// and strict mode turns it off whatever the switch says.
    #[test]
    fn upnp_follows_its_switch_and_strict_mode_overrides_it() {
        use crate::core::configuration::Configuration;
        use crate::core::database::Database;
        use crate::core::environment::Environment;
        use crate::core::netguard::Restrictions;
        use std::sync::Arc;

        let db = Arc::new(Database::open_in_memory().unwrap());
        db.migrate().unwrap();
        let cfg = Configuration::new(db);
        let env = Environment::at(std::env::temp_dir());
        let upnp = |limits: Restrictions| {
            super::build_session_options(&cfg, &env, limits)
                .listen
                .is_some_and(|l| l.enable_upnp_port_forwarding)
        };
        let strict = Restrictions { disable_upnp: true, ..Default::default() };

        assert!(upnp(Restrictions::default()), "on by default");
        assert!(!upnp(strict), "strict mode turns it off");
        cfg.set("libtorrent.enable_upnp", &false);
        assert!(!upnp(Restrictions::default()), "switched off");
    }

    /// The ipfilter.* settings map to a blocklist URL librqbit can load.
    #[test]
    fn ipfilter_settings_produce_blocklist_url() {
        use crate::core::configuration::Configuration;
        use crate::core::database::Database;
        use std::sync::Arc;

        let db = Arc::new(Database::open_in_memory().unwrap());
        db.migrate().unwrap();
        let cfg = Configuration::new(db);

        // Disabled -> no URL.
        assert!(super::ipfilter_url(&cfg).is_none());

        let file = std::env::temp_dir().join("nanotorrent-ipfilter-test.p2p");
        std::fs::write(&file, "test:1.2.3.0-1.2.3.255\n").unwrap();

        cfg.set("ipfilter.enabled", &true);
        cfg.set("ipfilter.file_path", &file.to_string_lossy().into_owned());

        let url = super::ipfilter_url(&cfg).unwrap();
        assert!(url.starts_with("file:///"), "was: {url}");
        assert!(url.ends_with("nanotorrent-ipfilter-test.p2p"), "was: {url}");

        // http URLs pass through untouched.
        cfg.set(
            "ipfilter.file_path",
            &String::from("https://example.com/list.p2p"),
        );
        assert_eq!(
            super::ipfilter_url(&cfg).as_deref(),
            Some("https://example.com/list.p2p")
        );

        let _ = std::fs::remove_file(&file);
    }

    /// End-to-end: build each of the three shapes with our own writer, then
    /// feed them to the reader the Add dialog uses.
    ///
    /// This used to assert that v2-only was *refused* with a readable message.
    /// It is now supported, so the assertion is the opposite one - and the
    /// dialog reading it matters as much as the session accepting it, because
    /// a dialog that refuses what the session would take is the same bug seen
    /// from the other side.
    #[test]
    fn every_torrent_shape_reaches_the_add_dialog() {
        let dir = crate::bittorrent::ScratchDir::new("v2-msg");
        let payload = dir.join("payload.bin");
        std::fs::write(&payload, vec![7u8; 300 * 1024]).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        use crate::bittorrent::torrent_create::TorrentVersion as V;

        let build = |v| {
            let input = crate::bittorrent::torrent_create::CreateInput {
                source: payload.clone(),
                trackers: vec![],
                comment: String::new(),
                private: false,
                piece_length: Some(256 * 1024),
                version: v,
            };
            rt.block_on(super::build_torrent(input, dir.join("t.torrent"))).unwrap()
        };

        // All three read, and all three agree on what is in the torrent -
        // the same file, the same size - whichever half the reader used.
        for (label, version) in [("v1", V::V1), ("hybrid", V::Hybrid), ("v2", V::V2)] {
            let parsed = crate::ui::torrentfile::parse(&build(version))
                .unwrap_or_else(|e| panic!("{label} did not reach the dialog: {e}"));
            assert_eq!(parsed.name, "payload.bin", "{label} name");
            assert_eq!(parsed.total_size, 300 * 1024, "{label} size");
            assert_eq!(parsed.files.len(), 1, "{label} file count");
        }

        // And each shape is prepared the right way round.
        let applied = |bytes: Vec<u8>| {
            let mut opts = librqbit::AddTorrentOptions::default();
            let out = crate::bittorrent::v2::apply(bytes.into(), &mut opts).unwrap();
            (out, opts)
        };

        let (synthetic, opts) = applied(build(V::V2));
        assert!(opts.override_info_hash.is_some(), "v2-only was not recognised");
        assert!(opts.piece_verifier.is_some(), "v2-only without its verifier");
        assert_eq!(crate::ui::torrentfile::parse(&synthetic).unwrap().files.len(), 1);
        let meta = crate::bittorrent::v2::parse(&build(V::V2)).unwrap().unwrap();
        assert_eq!(meta.layout.pieces.len(), 2, "300 KiB over 256 KiB pieces");

        // A hybrid keeps its v1 half - but must also carry the second hash, or
        // it only ever joins half of its swarm.
        match applied(build(V::Hybrid)).1.secondary_info_hash {
            Some(secondary) => {
                let meta = crate::bittorrent::v2::parse(&build(V::Hybrid))
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    secondary.0,
                    meta.info.truncated_info_hash(),
                    "the secondary hash is not the truncated v2 one"
                );
            }
            None => panic!("a hybrid was not recognised as one"),
        }

        let v1 = build(V::V1);
        let (out, opts) = applied(v1.clone());
        assert_eq!(out, v1, "a v1 torrent was reshaped");
        assert!(
            opts.secondary_info_hash.is_none() && opts.override_info_hash.is_none(),
            "a v1 torrent was treated as something else"
        );
    }

    /// End-to-end check of the create-torrent pipeline: build a torrent for
    /// a temp file with trackers/comment/private flag and verify the
    /// written .torrent parses back with everything attached.
    #[test]
    fn build_torrent_roundtrip() {
        let dir = std::env::temp_dir().join("nanotorrent-create-test");
        std::fs::create_dir_all(&dir).unwrap();
        let payload = dir.join("payload.bin");
        std::fs::write(&payload, vec![0x5Au8; 300 * 1024]).unwrap();
        let output = dir.join("out.torrent");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let input = crate::bittorrent::torrent_create::CreateInput {
            source: payload,
            trackers: vec![
                String::from("http://tracker.example.com/announce"),
                String::from("udp://tracker2.example.com:6969"),
            ],
            comment: String::from("test comment"),
            private: true,
            piece_length: Some(256 * 1024),
            version: crate::bittorrent::torrent_create::TorrentVersion::V1,
        };
        let bytes = rt.block_on(super::build_torrent(input, output.clone())).unwrap();

        let written = std::fs::read(&output).unwrap();
        assert_eq!(written, bytes);

        let parsed = librqbit::torrent_from_bytes(&written).unwrap();
        assert_eq!(
            parsed.announce.as_ref().map(|a| a.as_ref()),
            Some(&b"http://tracker.example.com/announce"[..])
        );
        assert_eq!(parsed.announce_list.len(), 2);
        assert!(parsed.info.data.private);
        assert_eq!(
            parsed.comment.as_ref().map(|c| c.as_ref()),
            Some(&b"test comment"[..])
        );
        assert_eq!(parsed.info.data.piece_length, 256 * 1024);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Helper for manual end-to-end testing: creates a .torrent file for a
    /// generated payload file. Run with:
    ///   NANOTORRENT_TEST_TORRENT_DIR=<dir> cargo test make_test_torrent -- --ignored
    #[test]
    #[ignore = "writes a test torrent to NANOTORRENT_TEST_TORRENT_DIR"]
    fn make_test_torrent() {
        let dir = std::path::PathBuf::from(std::env::var("NANOTORRENT_TEST_TORRENT_DIR").unwrap());
        let payload = dir.join("nanotorrent-test-payload.bin");
        std::fs::write(&payload, vec![0xABu8; 512 * 1024]).unwrap();

        let torrent = crate::bittorrent::torrent_create::build(
            &crate::bittorrent::torrent_create::CreateInput {
                source: payload.to_path_buf(),
                version: crate::bittorrent::torrent_create::TorrentVersion::V1,
                piece_length: None,
                trackers: vec![],
                comment: String::new(),
                private: false,
            },
        )
        .unwrap();

        std::fs::write(dir.join("nanotorrent-test.torrent"), torrent).unwrap();
    }

    /// A background error reads in the user's language, and still carries the
    /// detail the engine put in it.
    ///
    /// This is the regression the key/args split exists for: the message used
    /// to be formatted where it was raised, which had no translator, so a
    /// German window showed "Failed to pause Ubuntu: disk full" in the middle
    /// of otherwise German text. Asserting the German differs from the English
    /// is what makes going back to a formatted string fail here.
    #[test]
    fn a_background_error_is_translated_and_keeps_its_arguments() {
        use super::SessionError;
        use crate::ui::translator::Translator;

        let dir = std::path::Path::new("no-such-lang-dir");
        let err = SessionError::new("error_pause_named", ["Ubuntu", "disk full"]);

        let english = err.text(&Translator::load(dir, "en-US"));
        assert_eq!(english, "Failed to pause Ubuntu: disk full");

        let german = err.text(&Translator::load(dir, "de-DE"));
        assert_ne!(german, english, "de-DE fell back to English");
        for arg in ["Ubuntu", "disk full"] {
            assert!(german.contains(arg), "{arg:?} missing from {german:?}");
        }
        assert!(!german.contains('{'), "placeholder left unfilled: {german:?}");

        // Text that arrived already formed has nothing to translate around it,
        // and must come back exactly as it went in rather than as a key.
        let plain = SessionError::raw("a librqbit error");
        assert_eq!(plain.text(&Translator::load(dir, "de-DE")), "a librqbit error");
    }

    /// The bus has no unsubscribe: a subscriber leaves by dropping its
    /// receiver, and the next emit is what notices. Worth pinning, because the
    /// alternative failure is a sender kept forever for a receiver that is gone.
    #[test]
    fn events_reach_every_subscriber_and_dropped_ones_unregister() {
        use super::{EventBus, SessionError, SessionEvent};

        let bus = EventBus::default();
        let first = bus.subscribe();
        let second = bus.subscribe();

        bus.emit(SessionEvent::Error(SessionError::raw("one")));
        assert!(matches!(first.try_recv(), Ok(SessionEvent::Error(m)) if m == SessionError::raw("one")));
        assert!(matches!(second.try_recv(), Ok(SessionEvent::Error(m)) if m == SessionError::raw("one")));

        drop(second);
        bus.emit(SessionEvent::Error(SessionError::raw("two")));

        assert!(matches!(first.try_recv(), Ok(SessionEvent::Error(m)) if m == SessionError::raw("two")));
        assert_eq!(
            bus.0.lock().unwrap().len(),
            1,
            "the dropped subscriber should have been pruned on emit"
        );
    }
}

#[cfg(test)]
mod rarest_first_tests {
    use librqbit::pick_rarest;

    /// The queue as the engine yields it: (file rank, piece), rank ascending.
    fn queue(pieces: &[(usize, u32)]) -> impl Iterator<Item = (usize, u32)> + '_ {
        pieces.iter().copied()
    }

    /// The whole point. Everything else here guards a way of getting it wrong.
    #[test]
    fn the_rarest_piece_the_peer_can_serve_is_chosen() {
        let q = [(0, 0u32), (0, 1), (0, 2), (0, 3)];
        // Piece 2 is held by one peer, the rest by many.
        let avail = |p: u32| match p {
            2 => 1,
            _ => 9,
        };
        assert_eq!(pick_rarest(queue(&q), |_| true, avail), Some(2));
    }

    /// A rare piece the peer does not have is not a candidate.
    #[test]
    fn rarity_never_overrides_what_the_peer_actually_has() {
        let q = [(0, 0u32), (0, 1), (0, 2)];
        let avail = |p: u32| match p {
            2 => 1,
            1 => 4,
            _ => 9,
        };
        // The peer has everything except the rarest.
        assert_eq!(pick_rarest(queue(&q), |p| p != 2, avail), Some(1));
        // And when it has nothing, there is no candidate at all.
        assert_eq!(pick_rarest(queue(&q), |_| false, avail), None);
    }

    /// File priority outranks rarity: a rare piece in a less wanted file must
    /// not jump ahead of a common one in a more wanted file. This is the
    /// property that makes "download this file first" mean anything.
    #[test]
    fn file_priority_beats_rarity() {
        let q = [(0, 0u32), (0, 1), (1, 2), (1, 3)];
        let avail = |p: u32| match p {
            3 => 1, // rarest in the whole torrent, but rank 1
            0 => 8,
            1 => 5,
            _ => 7,
        };
        // Rank 0 wins outright; within it, the rarer of the two.
        assert_eq!(pick_rarest(queue(&q), |_| true, avail), Some(1));
    }

    /// ...but rarity still decides inside the lower rank once the higher one
    /// has nothing to give.
    #[test]
    fn rarity_decides_within_the_first_rank_that_has_a_candidate() {
        let q = [(0, 0u32), (0, 1), (1, 2), (1, 3)];
        let avail = |p: u32| match p {
            3 => 2,
            2 => 6,
            _ => 1,
        };
        // The peer has nothing from rank 0.
        assert_eq!(pick_rarest(queue(&q), |p| p >= 2, avail), Some(3));
    }

    /// Equal rarity keeps the order the engine produced - which is first
    /// piece, last piece, then the middle. Streaming depends on it, and it is
    /// the common case: in a healthy swarm every piece is equally available.
    #[test]
    fn ties_keep_the_engines_own_order() {
        // 0..5 comes out of the engine as 0, 4, 1, 2, 3.
        let q = [(0, 0u32), (0, 4), (0, 1), (0, 2), (0, 3)];
        assert_eq!(pick_rarest(queue(&q), |_| true, |_| 5), Some(0));
        // With the first piece unavailable, the last is next - not piece 1.
        assert_eq!(pick_rarest(queue(&q), |p| p != 0, |_| 5), Some(4));
    }

    /// No availability data yet - a torrent that has just started, before the
    /// first refresh - must behave exactly as the engine did before this
    /// existed: the first candidate in queue order.
    #[test]
    fn no_availability_data_reproduces_the_old_order() {
        let q = [(0, 0u32), (0, 4), (0, 1), (0, 2), (0, 3)];
        assert_eq!(pick_rarest(queue(&q), |_| true, |_| 0), Some(0));
        assert_eq!(pick_rarest(queue(&q), |p| p >= 2, |_| 0), Some(4));
    }

    /// An empty queue is not a panic.
    #[test]
    fn an_empty_queue_yields_nothing() {
        let q: [(usize, u32); 0] = [];
        assert_eq!(pick_rarest(queue(&q), |_| true, |_| 1), None);
    }

    /// The early exit must not change the answer.
    ///
    /// Scanning stops at the first piece only one peer holds, and stops
    /// looking at later ranks once any candidate is found. Both are
    /// optimisations, so both have to agree with an exhaustive search.
    #[test]
    fn the_early_exits_agree_with_an_exhaustive_search() {
        // A deterministic pseudo-random spread, so this covers a lot of shapes
        // without a dependency on a random generator.
        for seed in 0..200u32 {
            let mut q: Vec<(usize, u32)> = Vec::new();
            for i in 0..12u32 {
                let rank = ((seed / (i + 1)) % 3) as usize;
                q.push((rank, i));
            }
            // Ranks must ascend, which is what the engine guarantees.
            q.sort_by_key(|(rank, _)| *rank);

            let avail = |p: u32| ((seed.wrapping_mul(7) + p * 13) % 5) + 1;
            let has = |p: u32| (seed.wrapping_add(p)) % 4 != 0;

            let got = pick_rarest(q.iter().copied(), has, avail);

            // The exhaustive answer: lowest rank with a candidate, then lowest
            // availability, then earliest in the queue.
            let want = q
                .iter()
                .copied()
                .filter(|(_, p)| has(*p))
                .min_by_key(|(rank, p)| (*rank, avail(*p)))
                .map(|(_, p)| p);
            assert_eq!(got, want, "seed {seed} disagreed");
        }
    }
}

#[cfg(test)]
mod piece_map_tests {
    use super::Session;

    /// Every piece lands in exactly one column, and no column is empty.
    /// An off-by-one here drops the last piece or double-counts one, and the
    /// bar still looks plausible - which is why this is pinned rather than
    /// eyeballed.
    #[test]
    fn the_columns_tile_the_pieces_exactly() {
        for total in [1usize, 2, 3, 7, 64, 999, 100_003] {
            for columns in [1usize, 2, 3, 10, 256, 1920] {
                let seen = std::cell::RefCell::new(Vec::new());
                let out = Session::fold_pieces(total, columns, |i| {
                    seen.borrow_mut().push(i);
                    false
                });
                assert_eq!(out.len(), columns.min(total), "total={total} columns={columns}");
                let mut seen = seen.into_inner();
                seen.sort_unstable();
                assert_eq!(
                    seen,
                    (0..total).collect::<Vec<_>>(),
                    "total={total} columns={columns}: pieces were skipped or visited twice"
                );
            }
        }
    }

    /// The thing that makes it a map rather than a progress bar: a torrent
    /// holding only its LAST piece must light the last column and nothing
    /// else. A progress-bar implementation fills from the left and fails this.
    #[test]
    fn a_single_late_piece_lights_only_its_own_column() {
        let total = 1000;

        // One column per piece: that column is wholly lit.
        let out = Session::fold_pieces(total, total, |i| i == total - 1);
        assert_eq!(out[total - 1], 255, "the last column should be full");
        assert!(
            out[..total - 1].iter().all(|&v| v == 0),
            "everything before it should be empty"
        );

        // Aggregated ten-to-one: the column is PARTLY lit - one piece of ten -
        // and still the only one lit. Partial, not full, is the correct answer
        // here; asserting 255 was this test's own first bug.
        let out = Session::fold_pieces(total, 100, |i| i == total - 1);
        assert_eq!(out.len(), 100);
        assert_eq!(out[99], 255 / 10, "one piece of the last ten");
        assert!(
            out[..99].iter().all(|&v| v == 0),
            "everything before it should be empty, got {:?}",
            &out[..5]
        );
    }

    /// Fewer pieces than columns is the "exact amount of pieces" case: one
    /// column per piece, each wholly on or wholly off, never a partial shade.
    #[test]
    fn fewer_pieces_than_columns_gives_one_column_each() {
        let out = Session::fold_pieces(5, 1920, |i| i % 2 == 0);
        assert_eq!(out, vec![255, 0, 255, 0, 255]);
    }

    /// Aggregation reports the fraction held, so a half-done run reads as half
    /// lit rather than as done or as empty.
    #[test]
    fn an_aggregated_column_reports_its_fraction() {
        // 10 pieces into 2 columns; the first run is half held.
        let out = Session::fold_pieces(10, 2, |i| i < 3);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], (3 * 255 / 5) as u8, "3 of the first 5");
        assert_eq!(out[1], 0);
    }

    /// Degenerate inputs must not panic or divide by zero - a magnet with no
    /// metadata yet reports zero pieces every second until it resolves.
    #[test]
    fn nothing_to_draw_is_empty_not_a_panic() {
        assert!(Session::fold_pieces(0, 100, |_| true).is_empty());
        assert!(Session::fold_pieces(100, 0, |_| true).is_empty());
        assert!(Session::fold_pieces(0, 0, |_| true).is_empty());
    }
}

#[cfg(test)]
mod migrate_label_tests {
    use super::Session;
    use crate::core::configuration::{Configuration, Label};
    use crate::core::database::Database;
    use std::sync::Arc;

    fn cfg() -> Configuration {
        let db = Arc::new(Database::open_in_memory().unwrap());
        db.migrate().unwrap();
        Configuration::new(db)
    }

    /// A label the other client had and this one does not is created, and
    /// recorded as ours - that record is what a rollback deletes.
    #[test]
    fn a_new_label_is_created_and_journalled() {
        let cfg = cfg();
        let mut created = Vec::new();

        let id = Session::ensure_label(&cfg, "Films", &mut created).unwrap();
        assert_eq!(created, vec![id], "the new label must be journalled");
        assert!(cfg.get_labels().iter().any(|l| l.name == "Films"));
    }

    /// A label this build ALREADY has is reused, and must NOT be journalled:
    /// rolling back a cancelled migration may not delete a label that was
    /// here before it started.
    #[test]
    fn an_existing_label_is_reused_and_not_journalled() {
        let cfg = cfg();
        cfg.upsert_label(&Label {
            id: -1,
            name: "Music".to_string(),
            ..Default::default()
        });
        let mine = cfg.get_labels()[0].id;

        let mut created = Vec::new();
        let id = Session::ensure_label(&cfg, "Music", &mut created).unwrap();

        assert_eq!(id, mine);
        assert!(created.is_empty(), "an existing label must not be rolled back");
        assert_eq!(cfg.get_labels().len(), 1, "and must not be duplicated");
    }

    /// "Films" and "films" are one label to a person. Treating them as two
    /// would split a collection in half on import.
    #[test]
    fn matching_ignores_case() {
        let cfg = cfg();
        let mut created = Vec::new();
        let first = Session::ensure_label(&cfg, "Films", &mut created).unwrap();
        let second = Session::ensure_label(&cfg, "FILMS", &mut created).unwrap();

        assert_eq!(first, second);
        assert_eq!(created.len(), 1, "the second lookup created nothing");
        assert_eq!(cfg.get_labels().len(), 1);
    }

    /// Two torrents sharing a label must not create it twice.
    #[test]
    fn the_same_new_label_twice_is_created_once() {
        let cfg = cfg();
        let mut created = Vec::new();
        Session::ensure_label(&cfg, "Linux ISOs", &mut created);
        Session::ensure_label(&cfg, "Linux ISOs", &mut created);
        assert_eq!(created.len(), 1);
        assert_eq!(cfg.get_labels().len(), 1);
    }

    /// An empty or blank label is no label - creating one would leave an
    /// unnamed entry in the sidebar that nobody can select or delete.
    #[test]
    fn a_blank_label_is_no_label() {
        let cfg = cfg();
        let mut created = Vec::new();
        assert_eq!(Session::ensure_label(&cfg, "", &mut created), None);
        assert_eq!(Session::ensure_label(&cfg, "   ", &mut created), None);
        assert!(created.is_empty());
        assert!(cfg.get_labels().is_empty());
    }

    /// Whitespace around a name is the other client's formatting, not part of
    /// the name - " Films " and "Films" must land in the same label.
    #[test]
    fn surrounding_whitespace_is_not_part_of_the_name() {
        let cfg = cfg();
        let mut created = Vec::new();
        let a = Session::ensure_label(&cfg, "Films", &mut created).unwrap();
        let b = Session::ensure_label(&cfg, "  Films  ", &mut created).unwrap();
        assert_eq!(a, b);
        assert_eq!(cfg.get_labels().len(), 1);
    }

    /// The settings snapshot a rollback depends on: an unset value must come
    /// back unset, not as its default. Restoring the default would itself be
    /// a change the user never asked for.
    #[test]
    fn a_setting_is_restored_exactly_including_unset() {
        let cfg = cfg();
        // A key this build really seeds, so this tests the storage not a typo.
        let key = "default_save_path";
        let before = cfg
            .export_value(key)
            .expect("default_save_path should be a setting this build has");
        cfg.write_value(key, Some("\"xx-XX\""));
        assert_eq!(cfg.export_value(key).unwrap().as_deref(), Some("\"xx-XX\""));

        cfg.write_value(key, before.as_deref());
        assert_eq!(cfg.export_value(key).unwrap(), before, "not put back as it was");
    }
}

#[cfg(test)]
mod pending_magnet_tests {
    //! The pieces a magnet waiting for metadata is built from. The waiting
    //! itself needs a live engine and a swarm; what it is keyed by, called and
    //! remembered as does not.
    use super::{AddParams, magnet_add_options, magnet_display_name, magnet_label, magnet_wire_hash, parse_pending_magnets};

    const HEX: &str = "0123456789abcdef0123456789abcdef01234567";

    /// The key has to be the engine's own spelling of the hash - lowercase
    /// hex - or the row and the torrent it becomes would be two rows.
    #[test]
    fn hex_and_base32_hashes_key_the_same() {
        let hex = format!("magnet:?xt=urn:btih:{}", HEX.to_uppercase());
        let b32 = "magnet:?xt=urn:btih:AERUKZ4JVPG66AJDIVTYTK6N54ASGRLH";
        assert_eq!(magnet_wire_hash(&hex).as_deref(), Some(HEX));
        assert_eq!(magnet_wire_hash(b32).as_deref(), Some(HEX));
    }

    /// A v2-only link is known to the engine by its truncated hash, as
    /// `normalise_magnet` makes it.
    #[test]
    fn a_v2_only_link_keys_by_its_truncated_hash() {
        let v2 = "ab".repeat(32);
        let uri = format!("magnet:?xt=urn:btmh:1220{v2}");
        assert_eq!(magnet_wire_hash(&uri), Some("ab".repeat(20)));
    }

    #[test]
    fn a_link_without_a_hash_has_no_key() {
        assert_eq!(magnet_wire_hash("magnet:?dn=nothing"), None);
        assert_eq!(magnet_wire_hash("http://example.com/x.torrent"), None);
    }

    /// Browsers hand over `dn` encoded both ways.
    #[test]
    fn the_display_name_is_decoded() {
        let uri = format!("magnet:?xt=urn:btih:{HEX}&dn=Some+Thing%20%C3%A9&tr=udp%3A%2F%2Fx");
        assert_eq!(magnet_display_name(&uri).as_deref(), Some("Some Thing é"));
        // A stray % is kept, not an error.
        let odd = format!("magnet:?xt=urn:btih:{HEX}&dn=100%");
        assert_eq!(magnet_display_name(&odd).as_deref(), Some("100%"));
    }

    /// No name, or an empty one: the hash stands in, never a blank row.
    #[test]
    fn a_nameless_magnet_is_labelled_by_its_hash() {
        assert_eq!(magnet_label(&format!("magnet:?xt=urn:btih:{HEX}")), HEX);
        assert_eq!(magnet_label(&format!("magnet:?xt=urn:btih:{HEX}&dn=")), HEX);
    }

    /// A v2-only magnet gets the SHA-256 interceptor; its normalised rewrite
    /// would not, which is why the add path must ask of the link as given.
    #[test]
    fn a_v2_only_magnet_gets_the_v2_interceptor() {
        let db = std::sync::Arc::new(crate::core::database::Database::open_in_memory().unwrap());
        let uri = "magnet:?xt=urn:btmh:1220caf1e1c30e81cb361b9ee167c4aa64228a7fa4fa9f6105232b28ad099f3a302e&dn=x";
        let opts = magnet_add_options(&db, uri, &AddParams::default());
        assert!(opts.metadata_interceptor.is_some() && opts.piece_verifier.is_some());
        let fixed = crate::bittorrent::v2::normalise_magnet(uri);
        assert!(magnet_add_options(&db, &fixed, &AddParams::default()).metadata_interceptor.is_none());
    }

    #[test]
    fn the_saved_list_round_trips() {
        assert_eq!(
            parse_pending_magnets("aa:1,bb:0"),
            vec![("aa".to_string(), true), ("bb".to_string(), false)]
        );
        assert!(parse_pending_magnets("").is_empty());
        // Damage is skipped rather than restored as nonsense.
        assert_eq!(parse_pending_magnets(",junk,:1,cc:1"), vec![("cc".to_string(), true)]);
    }
}

#[cfg(test)]
#[path = "session_live_tests.rs"]
pub(crate) mod live_tests;
