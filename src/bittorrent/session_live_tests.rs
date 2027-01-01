//! Tests against a real, running [`Session`].
//!
//! Everything else in `session.rs` is tested a function at a time, which
//! cannot catch the failures that matter most to someone using the program: a
//! torrent made here that will not seed, a recheck that does not look at the
//! disk, a move that loses the torrent, a restart that forgets what was
//! running. These drive the same public methods the window and the web API
//! call, against an engine with real files under it.
//!
//! Each test gets its own profile and data folder under the temp directory and
//! never touches the network: DHT and local discovery are off, and strict mode
//! with a proxy on the discard port turns off UPnP and uTP as well. The only
//! trackers, web seeds and proxies any torrent here is given are the test's
//! own, on 127.0.0.1 (`test_net`). The listen port is 0, so tests running side
//! by side never fight over one.
//!
//! The torrents are made with `torrent_create::build`, so every one of these is
//! also a check that what the create dialog produces is accepted and verified
//! by the engine - the end-to-end half of the tests in `torrent_create`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{AddParams, AddTorrentSource, Session, SessionEvent};
use crate::bittorrent::torrent_create::{CreateInput, TorrentVersion, build};
use crate::bittorrent::torrentstatus::{State, TorrentStatus};
use crate::core::configuration::{Configuration, Label};
use crate::core::database::Database;
use crate::core::environment::Environment;

/// How long anything here may take. Generous, because a loaded CI machine
/// hashing in a debug build is slow; a pass takes well under a second.
const PATIENCE: Duration = Duration::from_secs(30);

/// One isolated session and the folders it owns.
pub(crate) struct Live {
    /// `None` only between the two halves of [`Live::restart`].
    pub(crate) session: Option<Arc<Session>>,
    pub(crate) db: Arc<Database>,
    cfg: Configuration,
    env: Environment,
    pub(crate) root: PathBuf,
}

impl Live {
    pub(crate) fn start(tag: &str) -> Live {
        let root = std::env::temp_dir().join(format!("nt-live-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("data")).unwrap();
        // macOS's temp folder is under /var, a symlink to /private/var, and a
        // path compared after the engine has resolved it would not match.
        // Not on Windows, where canonical means a \\?\ path nothing else uses.
        #[cfg(not(windows))]
        let root = root.canonicalize().unwrap();

        let db = Arc::new(Database::open_in_memory().unwrap());
        db.migrate().unwrap();
        let cfg = Configuration::new(db.clone());
        isolate(&cfg, &root.join("data"));

        let env = Environment::at(root.join("profile"));
        let session = Arc::new(Session::new(&env, db.clone(), &cfg).expect("the session did not start"));
        Live {
            session: Some(session),
            db,
            cfg,
            env,
            root,
        }
    }

    pub(crate) fn s(&self) -> &Session {
        self.session.as_deref().unwrap()
    }

    /// Where test data lives - also the default save path.
    pub(crate) fn data(&self) -> PathBuf {
        self.root.join("data")
    }

    /// Shut down the way the program does on exit, and start again on the
    /// same profile and database.
    fn restart(&mut self) {
        let old = self.session.take().unwrap();
        old.stop();
        drop(old);
        self.session =
            Some(Arc::new(Session::new(&self.env, self.db.clone(), &self.cfg).expect("no restart")));
    }

    /// The torrent's status, or a panic naming what is in the session instead.
    fn status(&self, hash: &str) -> TorrentStatus {
        self.s().torrent(hash).unwrap_or_else(|| {
            let have: Vec<_> = self.s().torrents(&Default::default()).into_iter().map(|t| t.name).collect();
            panic!("{hash} is not in the session; it holds {have:?}")
        })
    }

    /// Poll until `done` holds, or fail saying what was being waited for and
    /// what the torrent looked like when time ran out.
    pub(crate) fn wait(&self, hash: &str, what: &str, done: impl Fn(&TorrentStatus) -> bool) -> TorrentStatus {
        let start = Instant::now();
        loop {
            if let Some(t) = self.s().torrent(hash)
                && done(&t)
            {
                return t;
            }
            if start.elapsed() > PATIENCE {
                let now = self.s().torrent(hash);
                panic!(
                    "timed out waiting for {what}; the torrent is {:?}",
                    now.map(|t| (t.state, t.progress, t.paused, t.error, t.save_path))
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Remove a torrent and wait for the session to announce it gone.
    ///
    /// The event, not just `exists`: the lifecycle scan diffs once a second,
    /// and the same torrent added back before it has noticed the removal
    /// would look to it as if nothing had happened at all.
    fn remove(&self, hash: &str, delete_files: bool) {
        let events = self.s().subscribe();
        self.s().remove(hash, delete_files);
        loop {
            match events.recv_timeout(PATIENCE).expect("no remove event arrived") {
                SessionEvent::TorrentRemoved { hash: gone, .. } if gone == hash => break,
                _ => {}
            }
        }
        assert!(!self.s().exists(hash), "announced removed, still listed");
    }

    /// Add `bytes` the way the window's Add dialog does, and return the hash
    /// the session announced it under. For a v2-only torrent that is the hash
    /// the engine drives it by, which is what every other call takes.
    pub(crate) fn add(&self, bytes: Vec<u8>, save_path: &Path, start: bool) -> String {
        let events = self.s().subscribe();
        assert!(
            self.s().add_torrent(
                AddTorrentSource::TorrentFileBytes(bytes),
                AddParams {
                    save_path: Some(save_path.to_string_lossy().into_owned()),
                    start_torrent: start,
                    label_id: None,
                    ..Default::default()
                },
            ),
            "the add was refused before the engine saw it"
        );
        loop {
            match events.recv_timeout(PATIENCE).expect("no add event arrived") {
                SessionEvent::TorrentAdded { hash, .. } => return hash,
                SessionEvent::Error(err) => panic!("the add failed: {err:?}"),
                _ => {}
            }
        }
    }

    /// Make a torrent of `source` and add it, saved where the data already
    /// is - the create dialog's "add to session" - then wait for the engine
    /// to verify it and start seeding.
    pub(crate) fn seed(&self, source: &Path, version: TorrentVersion) -> String {
        let bytes = make(source, version);
        let hash = self.add(bytes, source.parent().unwrap(), true);
        self.wait(&hash, "the data to verify and seed", |t| {
            t.progress >= 1.0 && t.state == State::Uploading
        });
        hash
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            session.stop();
            // Before the folder goes: Windows will not delete a file the
            // engine still has open.
            drop(session);
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Settings for a session that talks to nobody.
fn isolate(cfg: &Configuration, data: &Path) {
    let save_path = serde_json::to_string(&data.to_string_lossy()).unwrap();
    for (key, value) in [
        ("libtorrent.enable_dht", "false"),
        // Not the session's own, but a test that starts the program around it
        // (the window tests) would otherwise ask GitHub for a new release and
        // fetch the GeoIP database.
        ("update_checks.enabled", "false"),
        ("geoip.enabled", "false"),
        ("libtorrent.enable_lsd", "false"),
        ("libtorrent.enable_utp", "false"),
        // Never ask the real router for a port: UPnP, NAT-PMP and PCP. Strict
        // mode below turns them off too; this says so without relying on it.
        ("libtorrent.enable_upnp", "false"),
        // Strict mode with a proxy and no interface switches off everything a
        // proxy cannot carry, UPnP and LSD included. Port 9 is discard:
        // nothing will ever answer.
        ("network.strict", "true"),
        ("libtorrent.proxy_type", "2"),
        ("libtorrent.proxy_host", "\"127.0.0.1\""),
        ("libtorrent.proxy_port", "9"),
        ("default_save_path", save_path.as_str()),
    ] {
        assert!(cfg.write_value(key, Some(value)), "no setting named {key}");
    }
    for mut iface in cfg.get_listen_interfaces() {
        iface.port = 0;
        cfg.upsert_listen_interface(&iface);
    }
}

/// Patterned bytes, different per `seed`, so no two files hash alike.
fn put(path: &Path, len: usize, seed: u8) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let data: Vec<u8> = (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect();
    std::fs::write(path, data).unwrap();
}

/// Copy a folder and everything in it.
pub(crate) fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A three-file folder, nested, with sizes that do not line up with a piece.
pub(crate) fn folder(at: &Path) -> PathBuf {
    put(&at.join("a.bin"), 40_000, 1);
    put(&at.join("sub/b.bin"), 70_001, 2);
    put(&at.join("sub/c.bin"), 5, 3);
    at.to_path_buf()
}

pub(crate) fn make(source: &Path, version: TorrentVersion) -> Vec<u8> {
    build(&CreateInput {
        source: source.to_path_buf(),
        version,
        piece_length: Some(16_384),
        trackers: vec![],
        comment: String::new(),
        private: false,
    })
    .unwrap()
}

/// What the create dialog makes, the engine accepts and verifies as complete
/// from the folder it was made from - every version, one file and many.
///
/// This is the check that matters for torrent creation: a torrent can parse,
/// carry every right key and still describe data that is not there, and then
/// it simply never seeds.
#[test]
fn a_created_torrent_seeds_from_where_it_was_made() {
    let live = Live::start("seed");
    for (i, version) in [TorrentVersion::V1, TorrentVersion::V2, TorrentVersion::Hybrid]
        .into_iter()
        .enumerate()
    {
        let single = live.data().join(format!("single-{i}.bin"));
        put(&single, 50_000, 10 + i as u8);
        live.seed(&single, version);

        let many = folder(&live.data().join(format!("folder-{i}")));
        let hash = live.seed(&many, version);
        // The folder holding the files directly - the torrent's own, here.
        assert_eq!(
            Path::new(&live.status(&hash).save_path),
            many,
            "{version:?} seeded from somewhere else"
        );
    }
}

/// Pause, resume and remove do what they say, and removing without "delete
/// files" leaves the data alone while removing with it does not.
#[test]
fn pause_resume_and_remove() {
    let live = Live::start("lifecycle");
    let source = folder(&live.data().join("payload"));
    let hash = live.seed(&source, TorrentVersion::V1);

    live.s().pause(&hash);
    live.wait(&hash, "the pause", |t| t.paused && t.state == State::UploadingPaused);
    live.s().resume(&hash);
    live.wait(&hash, "the resume", |t| !t.paused && t.state == State::Uploading);

    live.remove(&hash, false);
    assert!(source.join("a.bin").exists(), "a plain remove deleted the data");

    // Back in, then out again with its files.
    let hash = live.seed(&source, TorrentVersion::V1);
    live.remove(&hash, true);
    let start = Instant::now();
    while source.join("a.bin").exists() {
        assert!(start.elapsed() < PATIENCE, "remove with files left the data behind");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A label set on a torrent comes back by name from every reader - the
/// window's list, the web API, and `torrent()`, which plugins use.
///
/// `torrent()` once looked labels up in an empty table, so a plugin always
/// saw "" whatever the torrent was labelled.
#[test]
fn a_label_reaches_every_reader() {
    let live = Live::start("label");
    let single = live.data().join("labelled.bin");
    put(&single, 1000, 7);
    let hash = live.seed(&single, TorrentVersion::V1);

    live.cfg.upsert_label(&Label {
        id: -1,
        name: "Linux".into(),
        ..Default::default()
    });
    let id = live.s().label_id("linux").expect("label lookup is by name, any case");
    live.s().set_label(&hash, Some(id));

    assert_eq!(live.status(&hash).label_id, Some(id));
    assert_eq!(live.status(&hash).label_name, "Linux");
    let row = live
        .s()
        .torrents(&live.s().label_names())
        .into_iter()
        .find(|t| t.info_hash == hash)
        .unwrap();
    assert_eq!(row.label_name, "Linux");

    live.s().set_label(&hash, None);
    assert_eq!(live.status(&hash).label_name, "");
}

/// What was running comes back running after a restart, what was paused
/// stays paused, and a torrent's label and queue place survive with it.
#[test]
fn a_restart_keeps_torrents_and_their_state() {
    let mut live = Live::start("restart");
    let first = live.data().join("first.bin");
    put(&first, 30_000, 1);
    let running = live.seed(&first, TorrentVersion::V1);
    let paused = live.seed(&folder(&live.data().join("second")), TorrentVersion::Hybrid);

    live.s().pause(&paused);
    live.wait(&paused, "the pause", |t| t.paused);
    live.cfg.upsert_label(&Label {
        id: -1,
        name: "Kept".into(),
        ..Default::default()
    });
    let label = live.s().label_id("Kept").unwrap();
    live.s().set_label(&running, Some(label));
    let positions = (live.status(&running).queue_position, live.status(&paused).queue_position);

    live.restart();

    let r = live.wait(&running, "the running torrent to come back running", |t| {
        !t.paused && t.progress >= 1.0
    });
    assert_eq!(r.label_name, "Kept", "the label was lost");
    let p = live.wait(&paused, "the paused torrent to come back", |t| t.progress >= 1.0);
    assert!(p.paused, "a paused torrent was started by the restart");
    assert_eq!(
        (r.queue_position, p.queue_position),
        positions,
        "queue positions moved"
    );
}

/// A restart announces nothing for what it restored: no "added" for torrents
/// that were already there, and no "completed" for ones that finished long
/// ago - each would be a toast, a plugin hook and possibly an auto-move, on
/// every launch. While something added in the first second after startup IS
/// announced; that half is what [`Live::add`] waits on in every test here.
#[test]
fn a_restart_announces_nothing_for_what_it_restored() {
    let mut live = Live::start("quiet");
    let single = live.data().join("old.bin");
    put(&single, 30_000, 5);
    let hash = live.seed(&single, TorrentVersion::V1);

    live.restart();
    let events = live.s().subscribe();
    live.wait(&hash, "the restored torrent to verify", |t| {
        t.progress >= 1.0 && t.state == State::Uploading
    });
    // Three scan ticks: long enough for a wrong "added" or "completed" to
    // have been raised.
    std::thread::sleep(Duration::from_secs(3));
    let raised: Vec<_> = events.try_iter().collect();
    assert!(
        raised.iter().all(|e| !matches!(
            e,
            SessionEvent::TorrentAdded { .. } | SessionEvent::TorrentCompleted { .. }
        )),
        "the restart announced restored torrents: {raised:?}"
    );
}

/// Force recheck reads the disk rather than trusting what it knew: damage a
/// complete torrent's file and the recheck finds the piece missing; repair it
/// and the next recheck finds it whole again.
#[test]
fn recheck_reads_the_disk() {
    let live = Live::start("recheck");
    let single = live.data().join("checked.bin");
    put(&single, 100_000, 4);
    let original = std::fs::read(&single).unwrap();
    let hash = live.seed(&single, TorrentVersion::V1);

    // Pause first so nothing holds the file open for writing on Windows.
    live.s().pause(&hash);
    live.wait(&hash, "the pause", |t| t.paused);
    let mut damaged = original.clone();
    damaged[20_000] ^= 0xFF;
    std::fs::write(&single, &damaged).unwrap();

    live.s().recheck(&hash);
    // One 16 KiB piece of seven is bad: the rest must still be found. A
    // progress of 0 would mean nothing was read at all - which is what a
    // paused torrent used to show after a recheck, until it was started.
    let t = live.wait(&hash, "the recheck to find the damage", |t| {
        t.progress > 0.5 && t.progress < 1.0 && t.state != State::CheckingFiles
    });
    assert!(t.paused, "a recheck of a paused torrent started it");

    std::fs::write(&single, &original).unwrap();
    live.s().recheck(&hash);
    live.wait(&hash, "the repaired data to verify", |t| {
        t.progress >= 1.0 && t.state != State::CheckingFiles
    });
}

/// A torrent forgotten and added back - recheck, move, tracker edit - was
/// never removed, so the scan says neither "removed" nor "added" (a toast, and
/// every plugin's hooks), however long the engine is without it in between.
/// The gap is held open here: in a real re-add it is short, and the scan
/// falls in it only now and then.
#[test]
fn a_readd_is_neither_a_removal_nor_an_add() {
    let live = Live::start("readd-events");
    let single = live.data().join("readded.bin");
    put(&single, 30_000, 6);
    let hash = live.seed(&single, TorrentVersion::V1);
    let s = live.s();
    let events = s.subscribe();

    let handle = s.find(&hash).unwrap();
    let bytes = handle.metadata.load_full().unwrap().torrent_bytes.to_vec();
    let folder = handle.output_folder().to_string_lossy().into_owned();
    let mark = super::Readding::new(&s.readding, hash.clone());
    s.rt.block_on(s.rq().delete(librqbit::api::TorrentIdOrHash::Id(handle.id()), false)).unwrap();
    std::thread::sleep(Duration::from_secs(3)); // three scan ticks
    let back = librqbit::AddTorrent::from_bytes(bytes);
    s.rt.block_on(s.rq().add_torrent(back, Some(super::readd_options(false, folder)))).unwrap();
    drop(mark);
    std::thread::sleep(Duration::from_secs(3));

    let raised: Vec<_> = events.try_iter().collect();
    assert!(
        raised.iter().all(|e| !matches!(e, SessionEvent::TorrentAdded { .. } | SessionEvent::TorrentRemoved { .. })),
        "a re-add was announced: {raised:?}"
    );
}

/// Move storage moves the files and the torrent with them, and it keeps
/// seeding from the new place without downloading anything again.
///
/// The folder given is the one that will directly hold the files - the
/// engine's rule for an explicit folder - so a multi-file torrent's own
/// directory is named in it, as `manager::move_finished` does.
#[test]
fn move_storage_moves_files_and_torrent() {
    let live = Live::start("move");
    let source = folder(&live.data().join("moving"));
    let hash = live.seed(&source, TorrentVersion::V1);
    let moved = live.data().join("elsewhere").join("moving");

    live.s().move_storage(&hash, &moved.to_string_lossy());

    live.wait(&hash, "the torrent to seed from its new folder", |t| {
        Path::new(&t.save_path) == moved && t.progress >= 1.0
    });
    assert!(moved.join("sub/b.bin").exists(), "the data did not arrive");
    assert!(!source.join("sub/b.bin").exists(), "the data was copied, not moved");
}

/// Set location finds data that was moved by hand, including when the folder
/// picked is the one ABOVE the torrent's own - the easy mistake, which used
/// to start the whole download again into an empty folder.
///
/// Copied rather than moved: Windows may refuse to rename a folder while the
/// paused torrent still has its files open for reading, and the save path
/// asserted below already proves which copy the torrent is using.
#[test]
fn set_location_finds_data_moved_by_hand() {
    let live = Live::start("locate");
    let source = folder(&live.data().join("wandered"));
    let hash = live.seed(&source, TorrentVersion::V1);
    live.s().pause(&hash);
    live.wait(&hash, "the pause", |t| t.paused);

    let elsewhere = live.data().join("new-home");
    copy_tree(&source, &elsewhere.join("wandered"));

    // The parent, not the torrent's folder. Still paused, and still found:
    // the data is checked where it now is without starting the torrent.
    live.s().set_location(&hash, &elsewhere.to_string_lossy());
    // Waiting on the new path as well, not only on "complete and not
    // checking": the torrent was both of those BEFORE the call, and the
    // forget-and-re-add runs on the session's runtime, so on a busy machine
    // the old row was read back and the path assert below failed on it.
    let moved = elsewhere.join("wandered");
    let t = live.wait(&hash, "the moved data to verify", |t| {
        Path::new(&t.save_path) == moved && t.progress >= 1.0 && t.state != State::CheckingFiles
    });
    assert!(t.paused, "set location started a paused torrent");
    assert_eq!(Path::new(&t.save_path), elsewhere.join("wandered"));
    assert!(
        !live.data().join("new-home/a.bin").exists(),
        "files were created in the folder above instead of the data being found"
    );
}

/// Renaming a torrent's folder moves the data out from under the engine and
/// back: the torrent comes back complete and still paused at the new path, a
/// name already taken is refused without touching anything, and a torrent
/// pointed at a folder not named after it has nothing to rename.
#[test]
fn renaming_the_folder_keeps_the_data() {
    let live = Live::start("rename");
    let source = folder(&live.data().join("before"));
    let hash = live.seed(&source, TorrentVersion::V1);
    live.s().pause(&hash);
    live.wait(&hash, "the pause", |t| t.paused);

    live.s().rename(&hash, "after");
    let renamed = live.s().rename_folder(&hash, "after", false).expect("the folder renames");
    assert_eq!(renamed, live.data().join("after"));
    assert!(!source.exists(), "the old folder is still there");
    let t = live.wait(&hash, "the renamed data to verify", |t| {
        Path::new(&t.save_path) == renamed && t.progress >= 1.0 && t.state != State::CheckingFiles
    });
    assert!(t.paused, "renaming the folder started a paused torrent");
    assert_eq!(t.name, "after");

    std::fs::create_dir(live.data().join("taken")).unwrap();
    assert!(live.s().rename_folder(&hash, "taken", false).is_err());
    assert!(renamed.join("a.bin").exists(), "a refused rename moved the data");

    // Shown under another name now, but the folder holds only the torrent's
    // files, so it is still the torrent's own.
    live.s().rename(&hash, "something else");
    assert_eq!(live.s().rename_folder_target(&hash), Some(renamed.clone()));

    // Named after neither, with something else in it - the shape of a shared
    // folder Set Location pointed the torrent at. Not the torrent's to rename.
    std::fs::write(renamed.join("notes.txt"), b"mine").unwrap();
    assert!(live.s().rename_folder_target(&hash).is_none());

    // Named after the torrent, with something else in it: the window may
    // rename it, a plugin may not - a plugin sets both the name and the
    // location, so a name proves nothing about whose folder it is.
    live.s().rename(&hash, "after");
    assert_eq!(live.s().rename_folder_target(&hash), Some(renamed.clone()));
    let err = live.s().rename_folder(&hash, "elsewhere", true).expect_err("a plugin renamed a folder with other files in it");
    assert!(err.contains("no folder of its own"), "{err}");
    assert!(renamed.join("notes.txt").exists());
}

/// Issue #43, ".!nT" on incomplete files (engine patch 0027): a file is created
/// under the incomplete name, takes its real name once the check finds it
/// complete, takes it back when the option is switched off, and is deleted
/// under whichever name it has.
#[test]
fn incomplete_files_carry_the_extension_until_complete() {
    let mut live = Live::start("partext");
    assert!(live.cfg.write_value("downloads.incomplete_extension", Some("true")));
    live.restart();

    let source = folder(&live.data().join("src").join("parts"));
    let bytes = make(&source, TorrentVersion::V1);
    let target = live.data().join("dl").join("parts");
    let hash = live.add(bytes, &live.data().join("dl"), true);

    // Nobody to download from, so every file stays incomplete.
    let part = |rel: &str| target.join(format!("{rel}.!nT"));
    let start = Instant::now();
    while !(part("a.bin").exists() && part("sub/b.bin").exists()) {
        assert!(start.elapsed() < PATIENCE, "the incomplete files were not created");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!target.join("a.bin").exists(), "created under its real name");

    // The whole data, still under the incomplete names: the check finds it
    // complete and every file gets its real name.
    live.s().pause(&hash);
    live.wait(&hash, "the pause", |t| t.paused);
    for rel in ["a.bin", "sub/b.bin", "sub/c.bin"] {
        std::fs::copy(source.join(rel), part(rel)).unwrap();
    }
    live.s().recheck(&hash);
    live.wait(&hash, "the data to verify", |t| {
        t.progress >= 1.0 && t.state != State::CheckingFiles
    });
    for rel in ["a.bin", "sub/b.bin", "sub/c.bin"] {
        assert!(target.join(rel).exists(), "{rel} did not get its real name");
        assert!(!part(rel).exists(), "{rel}.!nT is still there");
    }

    // A second, single-file torrent left incomplete, then the option off: the
    // next check gives it its real name back although it is not complete.
    let lone = live.data().join("src").join("lone.bin");
    put(&lone, 50_000, 9);
    let lone_hash = live.add(make(&lone, TorrentVersion::V1), &live.data().join("dl"), true);
    let lone_part = live.data().join("dl").join("lone.bin.!nT");
    let start = Instant::now();
    while !lone_part.exists() {
        assert!(start.elapsed() < PATIENCE, "the incomplete file was not created");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        live.s().file_path(&lone_hash, 0),
        Some(lone_part.clone()),
        "Open file would look for the real name"
    );

    assert!(live.cfg.write_value("downloads.incomplete_extension", Some("false")));
    live.restart();
    live.s().recheck(&lone_hash);
    let lone_full = live.data().join("dl").join("lone.bin");
    let start = Instant::now();
    while !lone_full.exists() {
        assert!(start.elapsed() < PATIENCE, "switched off, the file kept its incomplete name");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!lone_part.exists());

    // Deleting with the data removes it under either name.
    assert!(live.cfg.write_value("downloads.incomplete_extension", Some("true")));
    live.restart();
    let before = live.s().engine_id(&lone_hash);
    live.s().recheck(&lone_hash);
    let start = Instant::now();
    while !lone_part.exists() {
        assert!(start.elapsed() < PATIENCE, "switched back on, the file kept its real name");
        std::thread::sleep(Duration::from_millis(50));
    }
    // Not while the recheck's forget-and-re-add is still under way: a remove
    // in the middle of it is lost. The old torrent is not checking either, so
    // its state alone cannot say the re-add is done - a new engine id can.
    let start = Instant::now();
    while live.s().engine_id(&lone_hash).is_none_or(|now| Some(now) == before) {
        assert!(start.elapsed() < PATIENCE, "the recheck never re-added the torrent");
        std::thread::sleep(Duration::from_millis(50));
    }
    live.wait(&lone_hash, "the recheck to end", |t| t.state != State::CheckingFiles);
    live.remove(&lone_hash, true);
    assert!(!lone_part.exists() && !lone_full.exists(), "the incomplete file was left behind");
}

/// What a v2 torrent is to the engine - its wire hash, its merkle verifier,
/// its hash provider, a hybrid's second swarm - comes from the add options,
/// which persistence does not store. A restart (or applying Preferences, which
/// rebuilds the engine the same way) used to bring a v2-only torrent back from
/// its synthetic v1 bytes: another hash, 0 %, and no piece that could ever
/// verify. Now every add of a `.torrent` goes through `v2::apply`.
#[test]
fn v2_torrents_are_still_v2_after_a_restart() {
    let mut live = Live::start("v2-restart");
    let v2 = live.seed(&folder(&live.data().join("v2")), TorrentVersion::V2);
    let hybrid = live.seed(&folder(&live.data().join("hybrid")), TorrentVersion::Hybrid);
    let v2_hash = live.status(&v2).info_hash_v2;
    assert!(v2_hash.is_some(), "the control: a v2-only torrent shows its v2 hash");

    live.restart();

    let t = live.wait(&v2, "the v2-only torrent to come back complete", |t| t.progress >= 1.0);
    assert_eq!(t.info_hash_v2, v2_hash, "it came back as a different torrent");
    // Only the merkle verifier can pass this: the synthetic `pieces` are filler.
    live.s().recheck(&v2);
    live.wait(&v2, "a recheck after the restart to find every piece", |t| {
        t.progress >= 1.0 && t.state != State::CheckingFiles
    });
    let handle = live.s().find(&hybrid).unwrap();
    assert!(handle.secondary_info_hash().is_some(), "the hybrid left its v2 swarm");
}

/// Recheck, move and tracker edits all forget a torrent and add it back from
/// its stored bytes. For a v2-only torrent those were the synthetic v1 bytes,
/// whose `pieces` are filler: the recheck failed every piece.
#[test]
fn a_v2_only_torrent_rechecks_complete() {
    let live = Live::start("v2-recheck");
    let hash = live.seed(&folder(&live.data().join("v2")), TorrentVersion::V2);
    live.s().recheck(&hash);
    live.wait(&hash, "the recheck to find every piece", |t| {
        t.progress >= 1.0 && t.state != State::CheckingFiles
    });
}

/// With an adding hook set, an add waits for its answer: a refusal is an
/// error event and no torrent, anything else is applied before the engine
/// sees the torrent. What the hook is told is checked too - it is what a
/// plugin's `on_torrent_adding` receives.
#[test]
fn an_adding_hook_decides_before_the_engine_sees_it() {
    use super::AddingDecision;
    use std::sync::Mutex;

    let live = Live::start("adding-hook");
    live.cfg.upsert_label(&Label { id: -1, name: "Films".into(), ..Default::default() });
    let told: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
    let log = told.clone();
    let decided = live.data().join("decided");
    let target = decided.to_string_lossy().into_owned();
    live.session.as_ref().unwrap().set_adding_hook(Some(Arc::new(move |info, reply| {
        log.lock().unwrap().push(info.clone());
        let decision = if info["name"] == "refused" {
            AddingDecision { reject: Some(String::from("not this one")), ..Default::default() }
        } else {
            AddingDecision {
                save_path: Some(target.clone()),
                label: Some(String::from("films")),
                paused: Some(true),
                ..Default::default()
            }
        };
        // Answered from another thread, as the plugin host does.
        std::thread::spawn(move || reply.send(decision));
    })));

    let source = folder(&live.data().join("film"));
    let hash = live.add(make(&source, TorrentVersion::V1), source.parent().unwrap(), true);
    live.wait(&hash, "the hook's folder, label and pause", |t| {
        t.paused && t.label_name == "Films" && Path::new(&t.save_path) == decided.join("film")
    });
    {
        let told = told.lock().unwrap();
        let info = &told[0];
        assert_eq!(info["name"], "film");
        assert_eq!(info["hash"], hash.as_str());
        assert_eq!(info["size"], 110_006);
        assert_eq!(info["files"].as_array().unwrap().len(), 3);
        assert_eq!(info["paused"], false);
        assert_eq!(info["magnet"], serde_json::Value::Null);
        assert_eq!(info["save_path"], live.data().to_string_lossy().as_ref());
    }

    let events = live.s().subscribe();
    let refused = folder(&live.data().join("refused"));
    live.s().add_torrent(
        AddTorrentSource::TorrentFileBytes(make(&refused, TorrentVersion::V1)),
        AddParams { start_torrent: true, ..Default::default() },
    );
    loop {
        match events.recv_timeout(PATIENCE).expect("no answer to the refused add") {
            SessionEvent::Error(err) => {
                assert_eq!(err.key, Some("error_add_refused"));
                assert_eq!(err.args, vec![String::from("refused"), String::from("not this one")]);
                break;
            }
            SessionEvent::TorrentAdded { name, .. } => panic!("{name} was added after it was refused"),
            _ => {}
        }
    }
    assert_eq!(live.s().torrents(&live.s().label_names()).len(), 1);
    live.session.as_ref().unwrap().set_adding_hook(None);
}

// ---- Two sessions, one swarm ------------------------------------------------
//
// Everything above runs one session against its own files. These run two - a
// seeder and a leecher - introduced by a tracker the test runs on loopback, so
// the bytes the leecher ends up with crossed the real peer protocol: the
// handshake, the bitfield, requests, hash checks and the writes to disk. Peer
// connections do not use the dead proxy `isolate` sets (`proxy_peers` is off
// by default), and the tracker is reached directly for the same reason
// (`proxy_trackers`), so nothing here goes further than 127.0.0.1.

use crate::bittorrent::test_net::{HttpServer, Socks5, Tracker, serve_range, tree};

/// Like [`make`], announcing to `tracker`.
pub(crate) fn make_tracked(source: &Path, version: TorrentVersion, tracker: &str) -> Vec<u8> {
    build(&CreateInput {
        source: source.to_path_buf(),
        version,
        piece_length: Some(16_384),
        trackers: vec![tracker.to_string()],
        comment: String::new(),
        private: false,
    })
    .unwrap()
}

/// `seeder` seeding `source` through a tracker, and a second session
/// downloading it at 4 KiB/s: connected, and part of the way, for as long as
/// a test needs a peer to show in a Peers tab. `source`'s a.bin is grown to
/// 1 MB first so "part of the way" lasts minutes, not seconds. The seeding
/// torrent's hash, and the tracker and peer, which must outlive the test.
pub(crate) fn slow_peer(tag: &str, seeder: &Live, source: &Path) -> (String, Tracker, Live) {
    put(&source.join("a.bin"), 1_000_000, 1);
    let tracker = Tracker::start();
    let bytes = make_tracked(source, TorrentVersion::V1, &tracker.url());
    let hash = seeder.add(bytes.clone(), source.parent().unwrap(), true);
    seeder.wait(&hash, "the data to verify and seed", |t| t.progress >= 1.0);
    let peer = Live::start(tag).with(&[
        ("libtorrent.enable_download_rate_limit", "true"),
        ("libtorrent.download_rate_limit", "4"),
    ]);
    peer.add(bytes, &peer.data(), true);
    (hash, tracker, peer)
}

impl Live {
    /// Write settings, then restart so the engine is built with them.
    fn with(mut self, settings: &[(&str, &str)]) -> Live {
        for (key, value) in settings {
            assert!(self.cfg.write_value(key, Some(value)), "no setting named {key}");
        }
        self.restart();
        self
    }

    /// Wait for a `TorrentCompleted` for `hash` on `events`.
    fn completed(events: &std::sync::mpsc::Receiver<SessionEvent>, hash: &str) {
        loop {
            match events.recv_timeout(PATIENCE).expect("no completed event arrived") {
                SessionEvent::TorrentCompleted { hash: done, .. } if done == hash => return,
                _ => {}
            }
        }
    }

    /// Add a magnet as the Add dialog does and return the hash it was
    /// announced under.
    fn add_magnet(&self, uri: &str) -> String {
        let events = self.s().subscribe();
        assert!(self.s().add_torrent(
            AddTorrentSource::MagnetUri(uri.to_string()),
            AddParams { start_torrent: true, ..Default::default() },
        ));
        loop {
            match events.recv_timeout(PATIENCE).expect("no add event arrived") {
                SessionEvent::TorrentAdded { hash, .. } => return hash,
                SessionEvent::Error(err) => panic!("the magnet failed: {err:?}"),
                _ => {}
            }
        }
    }
}

/// A torrent made and seeded by one session downloads into another over a
/// real peer connection, every file byte for byte - in all three versions,
/// since each speaks the wire protocol under a different hash and verifies
/// pieces differently (SHA-1 pieces, or v2 merkle trees) - and finishing is
/// announced as a completion, which is what notifications and plugins hang
/// off.
#[test]
fn a_torrent_downloads_from_another_session_byte_for_byte() {
    let tracker = Tracker::start();
    let seeder = Live::start("swarm-seed");
    let leecher = Live::start("swarm-leech");
    for version in [TorrentVersion::V1, TorrentVersion::V2, TorrentVersion::Hybrid] {
        let name = format!("payload-{version:?}");
        let source = folder(&seeder.data().join(&name));
        let bytes = make_tracked(&source, version, &tracker.url());
        let seeding = seeder.add(bytes.clone(), &seeder.data(), true);
        seeder.wait(&seeding, "the seeder to verify", |t| t.progress >= 1.0);

        let events = leecher.s().subscribe();
        let hash = leecher.add(bytes, &leecher.data(), true);
        assert_eq!(hash, seeding, "{version:?}: the two sessions disagree on the hash");
        Live::completed(&events, &hash);
        let t = leecher.wait(&hash, "the download to finish", |t| t.progress >= 1.0);
        assert_eq!(t.state, State::Uploading, "{version:?}: finished but not seeding");
        assert_eq!(
            tree(&leecher.data().join(&name)),
            tree(&source),
            "{version:?}: the downloaded files differ from the seeder's"
        );
    }
}

/// The magnet link "Copy magnet link" gives is all another session needs:
/// the file list comes from the peer (BEP 9), then the data - for a v1
/// torrent and for a v2-only one, whose link must name its SHA-256 hash
/// (`btmh`) for the metadata to be checked at all. The Add dialog's preview
/// resolves the same link to the same torrent without adding it.
#[test]
fn a_magnet_gets_its_metadata_and_data_from_a_peer() {
    use crate::core::utils::percent_encode;

    let tracker = Tracker::start();
    let seeder = Live::start("magnet-seed");
    let leecher = Live::start("magnet-leech");
    for version in [TorrentVersion::V1, TorrentVersion::V2] {
        let name = format!("linked-{version:?}");
        let source = folder(&seeder.data().join(&name));
        let bytes = make_tracked(&source, version, &tracker.url());
        let hash = seeder.add(bytes, &seeder.data(), true);
        let t = seeder.wait(&hash, "the seeder to verify", |t| t.progress >= 1.0);

        // What "Copy magnet link" gives, with the tracker a link would carry.
        let uri = format!(
            "{}&tr={}",
            seeder.s().magnet_uri(&hash, &t.name),
            percent_encode(tracker.url().as_bytes(), false)
        );

        // The preview first: it must not add anything.
        let slot = Arc::new(std::sync::Mutex::new(Vec::new()));
        leecher.s().resolve_magnet(uri.clone(), slot.clone());
        let start = Instant::now();
        let resolved = loop {
            if let Some(outcome) = slot.lock().unwrap().pop() {
                break outcome;
            }
            assert!(start.elapsed() < PATIENCE, "{version:?}: the preview never resolved");
            std::thread::sleep(Duration::from_millis(50));
        };
        let super::MagnetOutcome::Resolved { bytes, .. } = resolved else {
            panic!("{version:?}: the preview failed")
        };
        let info = crate::core::bencode::dict_get(&bytes, b"info").expect("the preview has no info dict");
        let shown = crate::core::bencode::dict_get(info, b"name").and_then(crate::core::bencode::string);
        assert_eq!(shown, Some(name.as_bytes()), "{version:?}: the preview names another torrent");
        assert!(leecher.s().torrents(&Default::default()).iter().all(|t| t.name != name));

        let added = leecher.add_magnet(&uri);
        assert_eq!(added, hash, "{version:?}: listed under another hash");
        leecher.wait(&hash, "the magnet to download", |t| t.progress >= 1.0);
        assert_eq!(tree(&leecher.data().join(&name)), tree(&source), "{version:?}: wrong bytes");
    }
}

/// With encryption required on both ends - outgoing on the leecher, incoming
/// on the seeder - the transfer still happens, over MSE/PE.
#[test]
fn peers_that_require_encryption_still_transfer() {
    let tracker = Tracker::start();
    let seeder = Live::start("mse-seed").with(&[("libtorrent.require_incoming_encryption", "true")]);
    let leecher = Live::start("mse-leech").with(&[("libtorrent.require_outgoing_encryption", "true")]);
    let source = folder(&seeder.data().join("secret"));
    let bytes = make_tracked(&source, TorrentVersion::V1, &tracker.url());
    let hash = seeder.add(bytes.clone(), &seeder.data(), true);
    seeder.wait(&hash, "the seeder to verify", |t| t.progress >= 1.0);

    leecher.add(bytes, &leecher.data(), true);
    leecher.wait(&hash, "the encrypted download", |t| t.progress >= 1.0);
    assert_eq!(tree(&leecher.data().join("secret")), tree(&source));
}

/// A web seed (BEP 19) added through the session downloads the torrent with
/// nobody else to get it from - and, with a proxy configured, fetches through
/// that proxy and never goes direct: a web seed is torrent payload, exactly
/// what a proxy is turned on to cover.
#[test]
fn a_web_seed_downloads_through_the_proxy() {
    let proxy = Socks5::start();
    let live = Live::start("webseed").with(&[("libtorrent.proxy_port", &proxy.port.to_string())]);

    let source = folder(&live.data().join("src").join("seeded"));
    let files: std::collections::HashMap<String, Vec<u8>> = tree(&source)
        .into_iter()
        .map(|(rel, data)| (format!("/ws/seeded/{rel}"), data))
        .collect();
    let server = HttpServer::start(move |req| match files.get(req.path()) {
        Some(data) => serve_range(req, data),
        None => crate::bittorrent::test_net::reply(404, b""),
    });

    let mut bytes = make(&source, TorrentVersion::V1);
    let url = server.url("/ws/");
    bytes.pop();
    bytes.extend_from_slice(format!("8:url-list{}:{url}e", url.len()).as_bytes());

    let hash = live.add(bytes, &live.data().join("dl"), true);
    live.wait(&hash, "the web seed to deliver", |t| t.progress >= 1.0);
    assert_eq!(tree(&live.data().join("dl").join("seeded")), tree(&source));
    assert_eq!(
        proxy.connections(),
        server.requests().len(),
        "a web seed request went around the proxy"
    );
}

impl Live {
    /// Wait until a re-add (recheck, move, tracker edit) has swapped the
    /// engine's torrent for a new one. Acting on the torrent in between is
    /// acting on the one about to be forgotten.
    fn readded(&self, hash: &str, before: Option<usize>) {
        let start = Instant::now();
        while self.s().engine_id(hash).is_none_or(|now| Some(now) == before) {
            assert!(start.elapsed() < PATIENCE, "the torrent was never re-added");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Wait until `count` passes `from`.
fn rises(what: &str, from: usize, count: impl Fn() -> usize) {
    let start = Instant::now();
    while count() <= from {
        assert!(start.elapsed() < PATIENCE, "{what} never happened");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A web seed served by `HttpServer` from `source`'s files, at `/ws/`, each
/// request held back by `delay` so a test can act while it is still going.
fn web_seeded(source: &Path, delay: Duration) -> (HttpServer, Vec<u8>) {
    let name = source.file_name().unwrap().to_string_lossy().into_owned();
    let files: std::collections::HashMap<String, Vec<u8>> = tree(source)
        .into_iter()
        .map(|(rel, data)| (format!("/ws/{name}/{rel}"), data))
        .collect();
    let server = HttpServer::start(move |req| {
        std::thread::sleep(delay);
        match files.get(req.path()) {
            Some(data) => serve_range(req, data),
            None => crate::bittorrent::test_net::reply(404, b""),
        }
    });
    let mut bytes = make(source, TorrentVersion::V1);
    let url = server.url("/ws/");
    bytes.pop();
    bytes.extend_from_slice(format!("8:url-list{}:{url}e", url.len()).as_bytes());
    (server, bytes)
}

/// The trackers a torrent announces to are the ones the Trackers tab shows
/// after an edit: one added by hand is asked for peers, an edited URL takes
/// the old one's place, one removed - even the .torrent's own - is not asked
/// again, and an invalid URL or an unknown one is refused without a re-add.
/// Reannounce asks again at once, unless the torrent is paused.
#[test]
fn tracker_edits_change_where_the_torrent_announces() {
    let (first, second) = (Tracker::every(1800), Tracker::every(1800));
    let live = Live::start("trackers");
    let source = folder(&live.data().join("announced"));
    let hash = live.add(make_tracked(&source, TorrentVersion::V1, &first.url()), &live.data(), true);
    live.wait(&hash, "the torrent to verify", |t| t.progress >= 1.0);
    rises("the first announce", 0, || first.announces());

    let before = live.s().engine_id(&hash);
    assert!(!live.s().add_tracker(&hash, "not a tracker", 0), "an invalid URL was accepted");
    assert!(!live.s().edit_tracker(&hash, "http://127.0.0.1:1/unknown", &second.url()));
    assert_eq!(live.s().engine_id(&hash), before, "a refused edit re-added the torrent");

    assert!(live.s().add_tracker(&hash, &second.url(), 1));
    live.readded(&hash, before);
    rises("an announce to the added tracker", 0, || second.announces());
    assert_eq!(live.s().tracker_tiers(&hash), vec![vec![first.url()], vec![second.url()]]);

    let (before, kept) = (live.s().engine_id(&hash), second.announces());
    live.s().remove_tracker(&hash, &first.url());
    live.readded(&hash, before);
    rises("an announce after the removal", kept, || second.announces());
    let (gone, asked) = (first.announces(), second.announces());
    live.s().reannounce(&hash);
    rises("the reannounce", asked, || second.announces());
    assert_eq!(first.announces(), gone, "a removed tracker was announced to");
    assert!(live.s().tracker_tiers(&hash).concat() == vec![second.url()]);

    // Edited back to the first: the first is asked again, in the second's place.
    let before = live.s().engine_id(&hash);
    assert!(live.s().edit_tracker(&hash, &second.url(), &first.url()));
    live.readded(&hash, before);
    rises("an announce to the edited URL", gone, || first.announces());
    assert!(live.s().tracker_tiers(&hash).concat() == vec![first.url()]);

    // Paused: a reannounce does nothing at all.
    live.s().pause(&hash);
    live.wait(&hash, "the pause", |t| t.paused);
    std::thread::sleep(Duration::from_millis(500));
    let quiet = first.announces();
    live.s().reannounce(&hash);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(first.announces(), quiet, "a paused torrent announced");
    assert!(live.wait(&hash, "still paused", |_| true).paused);
}

/// The share limit stops a seeder once it has given back what it was asked
/// to: with a global ratio limit on and "pause" as the action, a torrent
/// following the global setting is paused once its ratio passes it, and one
/// that says "no limit" for itself keeps seeding.
#[test]
fn a_seeder_stops_at_its_share_limit() {
    let tracker = Tracker::start();
    let seeder = Live::start("ratio-seed");
    let leecher = Live::start("ratio-leech");
    for (key, value) in [
        ("queue.share_limit_enabled", "true"),
        ("libtorrent.share_ratio_limit", "50"),
        ("queue.share_limit_action", "\"pause\""),
    ] {
        assert!(seeder.cfg.write_value(key, Some(value)), "no setting named {key}");
    }

    let mut hashes = Vec::new();
    for name in ["limited", "unlimited"] {
        let source = folder(&seeder.data().join(name));
        let bytes = make_tracked(&source, TorrentVersion::V1, &tracker.url());
        let hash = seeder.add(bytes.clone(), &seeder.data(), true);
        seeder.wait(&hash, "the seeder to verify", |t| t.progress >= 1.0);
        hashes.push((hash, bytes));
    }
    let (limited, unlimited) = (hashes[0].0.clone(), hashes[1].0.clone());
    seeder.s().set_ratio_limit(&unlimited, Some(0.0));
    assert_eq!(seeder.s().share_overrides(&unlimited), (Some(0.0), None));
    assert_eq!(seeder.s().share_overrides(&limited), (None, None));

    for (hash, bytes) in hashes {
        leecher.add(bytes, &leecher.data(), true);
        leecher.wait(&hash, "the download", |t| t.progress >= 1.0);
    }

    // The guard looks every ten seconds.
    let t = seeder.wait(&limited, "the limited seeder to pause", |t| t.paused);
    assert!(t.ratio >= 0.5, "paused below its limit: {}", t.ratio);
    let other = seeder.wait(&unlimited, "the other to have uploaded", |t| t.ratio >= 0.5);
    assert!(!other.paused, "a torrent with no limit of its own was paused");
}

/// A web seed keeps serving a torrent that was paused part-way and resumed:
/// the pause hangs up on every peer, the web seed's stand-in included, and a
/// seed that took that as "finished" would leave the torrent stuck.
#[test]
fn a_web_seed_comes_back_after_a_pause() {
    let proxy = Socks5::start();
    let live = Live::start("ws-pause").with(&[("libtorrent.proxy_port", &proxy.port.to_string())]);
    let source = folder(&live.data().join("src").join("paused"));
    let (_server, bytes) = web_seeded(&source, Duration::from_millis(200));

    let hash = live.add(bytes, &live.data().join("dl"), true);
    live.wait(&hash, "the first piece", |t| t.progress > 0.0);
    live.s().pause(&hash);
    let t = live.wait(&hash, "the pause", |t| t.paused);
    assert!(t.progress < 1.0, "too quick to pause part-way; the test proves nothing");
    live.s().resume(&hash);
    live.wait(&hash, "the rest from the web seed", |t| t.progress >= 1.0);
    assert_eq!(tree(&live.data().join("dl").join("paused")), tree(&source));
}

/// A web seed still serves a torrent after the program is restarted. The
/// restart restores torrents from the engine's own records, not through the
/// add that attached the seed the first time.
#[test]
fn a_web_seed_comes_back_after_a_restart() {
    let proxy = Socks5::start();
    let mut live = Live::start("ws-restart").with(&[("libtorrent.proxy_port", &proxy.port.to_string())]);
    let source = folder(&live.data().join("src").join("restarted"));
    let (_server, bytes) = web_seeded(&source, Duration::from_millis(200));

    let hash = live.add(bytes, &live.data().join("dl"), true);
    live.wait(&hash, "the first piece", |t| t.progress > 0.0);
    live.restart();
    let t = live.wait(&hash, "the restored torrent", |t| t.state != State::CheckingFiles);
    assert!(t.progress < 1.0, "too quick to restart part-way; the test proves nothing");
    live.wait(&hash, "the rest from the web seed", |t| t.progress >= 1.0);
    assert_eq!(tree(&live.data().join("dl").join("restarted")), tree(&source));
}

/// The index of the file called `name` (`/`-separated) in the Files tab.
fn file_index(live: &Live, hash: &str, name: &str) -> usize {
    live.s()
        .files(hash)
        .iter()
        .find(|f| f.name.replace('\\', "/") == name)
        .unwrap_or_else(|| panic!("no file {name}"))
        .index
}

/// A file set to "do not download" is not downloaded, the Files tab says
/// so, and setting it back to Normal brings it in after all - the same
/// switch in both directions.
#[test]
fn a_skipped_file_is_not_downloaded_until_it_is_wanted_again() {
    let tracker = Tracker::start();
    let seeder = Live::start("skip-seed");
    let leecher = Live::start("skip-leech");
    let source = folder(&seeder.data().join("picky"));
    let bytes = make_tracked(&source, TorrentVersion::V1, &tracker.url());
    let hash = seeder.add(bytes.clone(), &seeder.data(), true);
    seeder.wait(&hash, "the seeder to verify", |t| t.progress >= 1.0);

    leecher.add(bytes, &leecher.data(), false);
    let b = file_index(&leecher, &hash, "sub/b.bin");
    leecher.s().set_file_priority(&hash, b, 0);
    assert_eq!(leecher.s().file_priorities(&hash).get(&b), Some(&0));
    leecher.s().resume(&hash);
    let a = file_index(&leecher, &hash, "a.bin");
    let start = Instant::now();
    while leecher.s().files(&hash).iter().any(|f| f.included && f.progress < 1.0) {
        assert!(start.elapsed() < PATIENCE, "the wanted files never arrived");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(leecher.s().files(&hash)[a].included);
    let got = leecher.data().join("picky");
    assert_eq!(std::fs::read(got.join("a.bin")).unwrap(), std::fs::read(source.join("a.bin")).unwrap());
    let skipped = leecher.s().files(&hash).into_iter().find(|f| f.index == b).unwrap();
    assert!(!skipped.included, "the Files tab shows a skipped file as wanted");
    assert!(skipped.progress < 1.0, "the skipped file was downloaded anyway");

    leecher.s().set_file_priority(&hash, b, 1);
    assert!(leecher.s().file_priorities(&hash).is_empty(), "Normal is stored as no row");
    assert!(
        leecher.s().files(&hash).into_iter().find(|f| f.index == b).unwrap().included,
        "set back to Normal, the file is still left out"
    );
    leecher.wait(&hash, "the file wanted again", |t| t.progress >= 1.0);
    assert_eq!(tree(&got), tree(&source));
}

/// The queue limits running torrents in queue order: with room for one
/// seed, the first keeps seeding and the rest are paused; with room for all,
/// the queue starts them again. Those show as queued, not stopped. A torrent
/// paused by hand - before the queue looked, or while it was queued - is not
/// the queue's to start.
#[test]
fn the_queue_runs_only_as_many_as_allowed_in_order() {
    let live = Live::start("queue");
    let mut hashes = Vec::new();
    for name in ["q0", "q1", "q2", "q3"] {
        hashes.push(live.seed(&folder(&live.data().join(name)), TorrentVersion::V1));
    }
    // q3 is the user's: paused by hand, before the queue ever looked.
    live.s().pause(&hashes[3]);
    live.wait(&hashes[3], "the pause", |t| t.paused);
    // q2 goes to the top: the order is the queue's, not the order of adding.
    live.s().move_in_queue(&hashes[2], super::QueueMove::Top);
    assert_eq!(live.status(&hashes[2]).queue_position, 0);

    let rows = || live.s().torrents(&Default::default());
    live.s().enforce_queue(&rows(), 10, 10, 1);
    live.wait(&hashes[0], "the queue to pause the second", |t| t.paused);
    live.wait(&hashes[1], "the queue to pause the third", |t| t.paused);
    assert!(!live.status(&hashes[2]).paused, "the first in the queue was paused");
    // Said as qBittorrent says it: queued, not stopped - and the one paused by
    // hand still stopped.
    for h in &hashes[..2] {
        let t = live.status(h);
        assert_eq!(t.state, State::UploadingQueued, "paused by the queue, shown as {:?}", t.state);
    }
    assert_eq!(live.status(&hashes[3]).state, State::UploadingPaused);

    // Paused by hand while queued: the user's now, so it stays paused.
    live.s().pause(&hashes[1]);
    assert_eq!(live.status(&hashes[1]).state, State::UploadingPaused, "paused by hand, still shown as queued");

    live.s().enforce_queue(&rows(), 10, 10, 10);
    live.wait(&hashes[0], "the queue to start it again", |t| !t.paused);
    for h in &hashes[1..] {
        assert!(h == &hashes[2] || live.status(h).paused, "the queue started a torrent paused by hand");
    }
}

/// The kill switch, while running: an interface the session is bound to
/// that disappears pauses everything once - one error, not one a tick - and
/// applying Preferences that name a missing interface keeps the running
/// session instead of rebuilding into one that would go around it.
#[test]
fn a_lost_interface_pauses_everything_once() {
    let live = Live::start("binding");
    assert!(live.s().watch_binding(&live.cfg), "nothing bound is never lost");
    let hash = live.seed(&folder(&live.data().join("bound")), TorrentVersion::V1);

    assert!(live.cfg.write_value("network.bind_interface", Some("\"nt-no-such-interface\"")));
    let events = live.s().subscribe();
    assert!(!live.s().watch_binding(&live.cfg));
    live.wait(&hash, "everything to pause", |t| t.paused);
    assert!(!live.s().watch_binding(&live.cfg));
    let errors: Vec<_> = events
        .try_iter()
        .filter_map(|e| match e {
            SessionEvent::Error(err) => Some(err.key),
            _ => None,
        })
        .collect();
    assert_eq!(errors, vec![Some("error_interface_gone")], "warned other than once");

    // Applying Preferences now refuses, and the torrent is still here.
    let events = live.s().subscribe();
    live.s().apply_settings(&live.env, &live.cfg);
    match events.recv_timeout(PATIENCE).expect("no refusal arrived") {
        SessionEvent::Error(err) => assert!(err.args.concat().contains("nt-no-such-interface"), "{err:?}"),
        other => panic!("expected an error, got {other:?}"),
    }
    assert!(live.s().exists(&hash));
}

/// Applying Preferences rebuilds the engine, and every torrent comes through
/// it as it was: complete, the running one running, the paused one paused.
#[test]
fn applying_preferences_keeps_every_torrent_as_it_was() {
    let live = Live::start("apply");
    let running = live.seed(&folder(&live.data().join("running")), TorrentVersion::V1);
    let paused = live.seed(&folder(&live.data().join("paused")), TorrentVersion::V2);
    live.s().pause(&paused);
    live.wait(&paused, "the pause", |t| t.paused);
    let port = live.s().listen_port();

    let engine = live.s().rq();
    live.s().apply_settings(&live.env, &live.cfg);
    let start = Instant::now();
    while Arc::ptr_eq(&engine, &live.s().rq()) {
        assert!(start.elapsed() < PATIENCE, "the engine was never rebuilt");
        std::thread::sleep(Duration::from_millis(20));
    }

    live.wait(&running, "the running torrent to be running again", |t| {
        !t.paused && t.progress >= 1.0 && t.state == State::Uploading
    });
    let p = live.wait(&paused, "the paused torrent to come back", |t| t.progress >= 1.0);
    assert!(p.paused, "applying Preferences started a paused torrent");
    assert!(live.s().listen_port().is_some() && port.is_some());
}

/// A Transmission install, as the migration reads it: `torrents/<stem>.torrent`
/// and `resume/<stem>.resume`, the resume naming the data's folder and a label.
fn transmission_install(at: &Path, torrents: &[(&Path, &[u8])]) {
    use crate::core::bencode::build;
    std::fs::create_dir_all(at.join("torrents")).unwrap();
    std::fs::create_dir_all(at.join("resume")).unwrap();
    for (source, bytes) in torrents {
        let stem = source.file_name().unwrap().to_string_lossy().into_owned();
        std::fs::write(at.join("torrents").join(format!("{stem}.torrent")), bytes).unwrap();
        let destination = source.parent().unwrap().to_string_lossy().into_owned();
        std::fs::write(
            at.join("resume").join(format!("{stem}.resume")),
            build::dict(&[
                ("destination", build::str(&destination)),
                ("labels", build::list(&[build::str("Films")])),
            ]),
        )
        .unwrap();
    }
}

/// Migrating from another client brings its torrents across pointed at the
/// data it already has - every one complete without downloading a byte -
/// with its label (created here, once, for both), and leaves alone a torrent
/// that is already in this session.
#[test]
fn a_migration_brings_torrents_with_their_data_and_labels() {
    use crate::core::migrate::{Phase, Source};
    use std::sync::atomic::AtomicBool;

    let live = Live::start("migrate");
    let old = live.data().join("transmission-downloads");
    let (one, two, here) = (folder(&old.join("one")), folder(&old.join("two")), folder(&old.join("here")));
    let (b1, b2, b3) = (
        make(&one, TorrentVersion::V1),
        make(&two, TorrentVersion::Hybrid),
        make(&here, TorrentVersion::V1),
    );
    let already = live.add(b3.clone(), &old, true);
    let install = live.root.join("transmission");
    transmission_install(&install, &[(&one, &b1), (&two, &b2), (&here, &b3)]);

    let mut phases = Vec::new();
    let report = live
        .s()
        .migrate_from(Source::Transmission, &install, Default::default(), &AtomicBool::new(false), |p| {
            phases.push(p.phase)
        })
        .expect("the migration failed");
    assert_eq!((report.imported, report.skipped, report.failed, report.cancelled), (2, 1, 0, false));
    assert_eq!(phases.first(), Some(&Phase::Scanning));
    assert_eq!(phases.last(), Some(&Phase::Done));

    let films = live.s().label_id("Films").expect("the label was not created");
    for bytes in [&b1, &b2, &b3] {
        let info = crate::core::bencode::dict_get(bytes, b"info").unwrap();
        let hash = crate::bittorrent::metainfo::info_hashes(info).0.unwrap();
        // The adds land on the session's runtime, after the call returns.
        let start = Instant::now();
        while !live.s().exists(&hash) {
            assert!(start.elapsed() < PATIENCE, "a migrated torrent never arrived");
            std::thread::sleep(Duration::from_millis(20));
        }
        let t = live.wait(&hash, "the migrated data to verify", |t| {
            t.progress >= 1.0 && t.state == State::Uploading
        });
        assert_eq!(Path::new(&t.save_path), old.join(&t.name), "{} is not where its data is", t.name);
        if t.info_hash != already {
            assert_eq!(t.label_id, Some(films), "{} lost its label", t.name);
        }
    }
    assert_eq!(live.s().torrents(&Default::default()).len(), 3);
}

/// Issue #55: a migration can bring the list across paused, and Resume all /
/// Pause all then act on every torrent at once.
#[test]
fn a_paused_migration_then_resume_all_and_pause_all() {
    use crate::core::migrate::Source;
    use std::sync::atomic::AtomicBool;

    let live = Live::start("migrate-paused");
    let old = live.data().join("transmission-downloads");
    let (one, two) = (folder(&old.join("one")), folder(&old.join("two")));
    let (b1, b2) = (make(&one, TorrentVersion::V1), make(&two, TorrentVersion::V1));
    let install = live.root.join("transmission");
    transmission_install(&install, &[(&one, &b1), (&two, &b2)]);

    let options = super::ImportOptions { paused: true, ..Default::default() };
    let report = live
        .s()
        .migrate_from(Source::Transmission, &install, options, &AtomicBool::new(false), |_| {})
        .expect("the migration failed");
    assert_eq!(report.imported, 2);

    let hashes: Vec<String> = [&b1, &b2]
        .iter()
        .map(|b| {
            let info = crate::core::bencode::dict_get(b, b"info").unwrap();
            crate::bittorrent::metainfo::info_hashes(info).0.unwrap()
        })
        .collect();
    let all = |what: &str, f: &dyn Fn(&TorrentStatus) -> bool| {
        for h in &hashes {
            live.wait(h, what, |t| f(t));
        }
    };
    // Added paused, nothing is checked yet - which is the point: a big list
    // is not hashed all at once. It shows as paused at 0% until resumed.
    all("the migrated torrent to stay paused", &|t| t.paused && t.state == State::DownloadingPaused);
    live.s().set_all_paused(false);
    all("Resume all to start it", &|t| !t.paused && t.state == State::Uploading);
    live.s().set_all_paused(true);
    all("Pause all to stop it", &|t| t.paused && t.state == State::UploadingPaused);
}

/// Cancelling a migration undoes it: what it added is removed again - its
/// data left on disk, since it was the other client's - and a label it made
/// up is deleted, while what was here before is untouched.
#[test]
fn a_cancelled_migration_is_rolled_back() {
    use crate::core::migrate::{Phase, Source};
    use std::sync::atomic::{AtomicBool, Ordering};

    let live = Live::start("migrate-cancel");
    let old = live.data().join("old");
    let sources: Vec<PathBuf> = ["a", "b", "c"].iter().map(|n| folder(&old.join(n))).collect();
    let bytes: Vec<Vec<u8>> = sources.iter().map(|s| make(s, TorrentVersion::V1)).collect();
    let mine = live.seed(&folder(&live.data().join("mine")), TorrentVersion::V1);
    let install = live.root.join("transmission");
    let pairs: Vec<(&Path, &[u8])> = sources.iter().map(|p| p.as_path()).zip(bytes.iter().map(|b| b.as_slice())).collect();
    transmission_install(&install, &pairs);

    let cancel = AtomicBool::new(false);
    let mut reverting = false;
    let report = live
        .s()
        .migrate_from(Source::Transmission, &install, Default::default(), &cancel, |p| {
            // Two in, then the Cancel button.
            if p.phase == Phase::Adding && p.done == 1 {
                cancel.store(true, Ordering::Relaxed);
            }
            reverting |= p.phase == Phase::Reverting;
        })
        .unwrap();
    assert!(report.cancelled && reverting);
    assert_eq!((report.imported, report.reverted), (0, 2));

    let left: Vec<String> = live.s().torrents(&Default::default()).into_iter().map(|t| t.info_hash).collect();
    assert_eq!(left, vec![mine], "the rollback left torrents behind or took one it had not added");
    assert!(live.s().label_id("Films").is_none(), "the label it made up is still there");
    for s in &sources {
        assert!(s.join("a.bin").exists(), "the rollback deleted the other client's data");
    }
}

/// From PicoTorrent, the settings this build shares come across too, and
/// "remove what is here first" empties the list before adding - the files
/// of what it removed left where they are.
#[test]
fn a_picotorrent_migration_purges_first_and_brings_settings() {
    use crate::core::migrate::Source;
    use std::sync::atomic::AtomicBool;

    let live = Live::start("migrate-pico");
    let old = folder(&live.data().join("pico-data").join("film"));
    let torrent = make(&old, TorrentVersion::V1);
    let info = crate::core::bencode::dict_get(&torrent, b"info").unwrap();
    let (hash, _) = crate::bittorrent::metainfo::info_hashes(info);
    let hash = hash.unwrap();
    let mut resume = b"d4:info".to_vec();
    resume.extend_from_slice(info);
    resume.extend_from_slice(&crate::core::bencode::build::str("save_path"));
    resume.extend_from_slice(&crate::core::bencode::build::str(&old.parent().unwrap().to_string_lossy()));
    resume.push(b'e');

    let db = live.root.join("PicoTorrent.sqlite");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE torrent (info_hash TEXT PRIMARY KEY, queue_position INTEGER, label_id INTEGER);
         CREATE TABLE torrent_magnet_uri (info_hash TEXT, magnet_uri TEXT, save_path TEXT);
         CREATE TABLE torrent_resume_data (info_hash TEXT, resume_data BLOB);
         CREATE TABLE setting (id INTEGER PRIMARY KEY, key TEXT UNIQUE, value TEXT);
         INSERT INTO setting (key, value) VALUES ('libtorrent.enable_pex', 'false');
         INSERT INTO setting (key, value) VALUES ('no.such.setting', 'true');",
    )
    .unwrap();
    conn.execute("INSERT INTO torrent VALUES (?1, 0, NULL)", [&hash]).unwrap();
    conn.execute("INSERT INTO torrent_resume_data VALUES (?1, ?2)", rusqlite::params![hash, resume]).unwrap();
    drop(conn);

    let before = folder(&live.data().join("before"));
    let gone = live.seed(&before, TorrentVersion::V1);
    assert!(live.cfg.get_bool("libtorrent.enable_pex"), "the control: PeX starts on");

    let report = live
        .s()
        .migrate_from(
            Source::PicoTorrent,
            &db,
            super::ImportOptions { purge: true, settings: true, paused: false },
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
    assert_eq!((report.imported, report.settings), (1, 1), "{report:?}");
    assert!(!live.s().exists(&gone), "the purge left a torrent behind");
    assert!(before.join("a.bin").exists(), "the purge deleted data");
    assert!(!live.cfg.get_bool("libtorrent.enable_pex"), "the setting did not come across");
    live.wait(&hash, "the migrated torrent to find its data", |t| t.progress >= 1.0);
}

/// A magnet nobody is seeding yet stays in the list, "Downloading metadata",
/// through a restart - and resolves and downloads once a seeder turns up. One
/// added stopped stays stopped through the restart and costs nothing until
/// started; Pause and Resume stop and restart the asking; adding the same link
/// twice is a duplicate, not a second row; and removing one that never
/// resolved leaves nothing behind.
#[test]
fn a_waiting_magnet_survives_a_restart_and_resolves_later() {
    use crate::core::utils::percent_encode;

    let tracker = Tracker::start();
    let seeder = Live::start("late-seed");
    let mut leecher = Live::start("late-leech");
    let tr = percent_encode(tracker.url().as_bytes(), false);
    let link = |source: &Path, version| {
        let bytes = make_tracked(source, version, &tracker.url());
        let info = crate::core::bencode::dict_get(&bytes, b"info").unwrap();
        let (v1, _) = crate::bittorrent::metainfo::info_hashes(info);
        let hash = v1.unwrap();
        (bytes, hash.clone(), format!("magnet:?xt=urn:btih:{hash}&dn=late&tr={tr}"))
    };
    let (bytes, hash, uri) = link(&folder(&seeder.data().join("late")), TorrentVersion::V1);
    let (_, stopped, stopped_uri) = link(&folder(&seeder.data().join("never")), TorrentVersion::V1);

    assert!(leecher.s().add_torrent(
        AddTorrentSource::MagnetUri(uri.clone()),
        AddParams { start_torrent: true, ..Default::default() },
    ));
    let t = leecher.status(&hash);
    assert_eq!((t.state, t.paused, t.name.as_str()), (State::DownloadingMetadata, false, "late"));

    // The same link again: announced as a duplicate, still one row.
    let events = leecher.s().subscribe();
    assert!(leecher.s().add_torrent(AddTorrentSource::MagnetUri(uri.clone()), AddParams::default()));
    assert!(matches!(
        events.recv_timeout(PATIENCE),
        Ok(SessionEvent::TorrentDuplicate { hash: h, .. }) if h == hash
    ));

    assert!(leecher.s().add_torrent(
        AddTorrentSource::MagnetUri(stopped_uri.clone()),
        AddParams { start_torrent: false, ..Default::default() },
    ));
    assert_eq!(leecher.status(&stopped).state, State::DownloadingPaused);

    // Pause and resume the one that is asking.
    leecher.s().pause(&hash);
    assert!(leecher.status(&hash).paused);
    leecher.s().resume(&hash);
    assert_eq!(leecher.status(&hash).state, State::DownloadingMetadata);

    leecher.restart();
    assert_eq!(leecher.status(&hash).state, State::DownloadingMetadata, "the restart lost the fetch");
    assert_eq!(leecher.status(&stopped).state, State::DownloadingPaused, "the restart started a stopped magnet");

    // Never in the engine, so gone at once - no scan tick to wait for.
    leecher.s().remove(&stopped, true);
    assert!(!leecher.s().exists(&stopped));

    // Now someone seeds it.
    seeder.add(bytes, &seeder.data(), true);
    leecher.wait(&hash, "the late magnet to download", |t| t.progress >= 1.0);
    assert_eq!(tree(&leecher.data().join("late")), tree(&seeder.data().join("late")));
    assert!(!leecher.data().join("never").exists(), "a removed magnet left files");
}

/// The share limit's other action: a torrent that reaches its own seeding
/// limit is removed from the list - announced as removed, its data kept.
#[test]
fn a_seeder_past_its_limit_can_be_removed_instead() {
    let tracker = Tracker::start();
    let seeder = Live::start("ratio-remove-seed");
    let leecher = Live::start("ratio-remove-leech");
    // The action is the global setting's, so the switch is on - with the
    // global ratio (2.0 by default) out of reach.
    assert!(seeder.cfg.write_value("queue.share_limit_enabled", Some("true")));
    assert!(seeder.cfg.write_value("queue.share_limit_action", Some("\"remove\"")));

    let source = folder(&seeder.data().join("given"));
    let bytes = make_tracked(&source, TorrentVersion::V1, &tracker.url());
    let hash = seeder.add(bytes.clone(), &seeder.data(), true);
    seeder.wait(&hash, "the seeder to verify", |t| t.progress >= 1.0);
    // Its own limit, under the global one.
    seeder.s().set_ratio_limit(&hash, Some(0.5));
    seeder.s().set_seed_time_limit(&hash, Some(10_000));
    assert_eq!(seeder.s().share_overrides(&hash), (Some(0.5), Some(10_000)));

    let events = seeder.s().subscribe();
    leecher.add(bytes, &leecher.data(), true);
    leecher.wait(&hash, "the download", |t| t.progress >= 1.0);
    loop {
        match events.recv_timeout(PATIENCE).expect("the seeder was never removed") {
            SessionEvent::TorrentRemoved { hash: gone, .. } if gone == hash => break,
            _ => {}
        }
    }
    assert!(!seeder.s().exists(&hash));
    assert!(source.join("a.bin").exists(), "\"remove\" deleted the data");
}

/// What the details panel reads while a transfer is going on: the peer is
/// listed with what it sent, the trackers tab has the tracker and its tier,
/// and the piece map fills in. Read on the leecher, mid-download - which is
/// slowed by a download limit so there is a "mid", and takes as long as that
/// limit says it must.
#[test]
fn the_details_tabs_describe_a_live_transfer() {
    let tracker = Tracker::start();
    let seeder = Live::start("details-seed");
    let leecher = Live::start("details-leech").with(&[
        ("libtorrent.enable_download_rate_limit", "true"),
        ("libtorrent.download_rate_limit", "16"),
    ]);
    let source = folder(&seeder.data().join("watched"));
    // Hybrid: in both swarms, so the Trackers tab has a row for each.
    let bytes = make_tracked(&source, TorrentVersion::Hybrid, &tracker.url());
    let hash = seeder.add(bytes.clone(), &seeder.data(), true);
    seeder.wait(&hash, "the seeder to verify", |t| t.progress >= 1.0);
    leecher.add(bytes, &leecher.data(), true);
    let began = Instant::now();

    let start = Instant::now();
    let peers = loop {
        let peers = leecher.s().peers(&hash);
        if peers.iter().any(|p| p.fetched_bytes > 0) {
            break peers;
        }
        assert!(start.elapsed() < PATIENCE, "the seeder never showed up as a peer: {:?}", peers.len());
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(peers.iter().all(|p| p.addr.starts_with("127.0.0.1:")), "{:?}", peers.iter().map(|p| &p.addr).collect::<Vec<_>>());
    // The rest of the row the qBittorrent API's `sync/torrentPeers` reads.
    let got = peers.iter().find(|p| p.fetched_bytes > 0).unwrap();
    assert_eq!(got.connection, "tcp");
    assert!(!got.client.is_empty(), "the seeder's extended handshake names its client");
    assert_eq!(got.progress, 1.0, "the seeder announced every piece");

    let tr = crate::ui::translator::Translator::load(Path::new("no-such-lang-dir"), "en-US");
    // No reannounce, pause or restart: a hybrid added running announces in
    // its v2 swarm too (vendor patch 0033 - the engine's add used to ask under
    // the v1 hash alone until the torrent was next started).
    let start = Instant::now();
    let rows = loop {
        let rows = leecher.s().tracker_rows(&hash, &tr);
        if rows.iter().any(|r| r.label == "BitTorrent v2") {
            break rows;
        }
        assert!(start.elapsed() < PATIENCE, "the v2 swarm's announce never showed");
        std::thread::sleep(Duration::from_millis(50));
    };
    let tracked: Vec<_> = rows
        .iter()
        .filter(|r| r.kind == super::TrackerRowKind::Tracker && r.label.trim() == tracker.url())
        .collect();
    assert_eq!(tracked.len(), 2, "one row per swarm");
    assert!(tracked.iter().all(|r| r.status == "Working" && r.fails == 0));

    let map = leecher.s().piece_map(&hash, 4);
    assert_eq!(map.have.len(), 4);
    leecher.wait(&hash, "the download", |t| t.progress >= 1.0);
    // 107 KiB at 16 KiB/s is over six seconds; well under half of that is
    // generous for whatever burst the limiter allows.
    assert!(began.elapsed() > Duration::from_secs(2), "the download limit was not applied");
    let map = leecher.s().piece_map(&hash, 4);
    assert!(map.have.iter().all(|c| *c == u8::MAX), "complete, but the map is not full: {:?}", map.have);

    // Paused, the trackers say so rather than showing stale counts.
    leecher.s().pause(&hash);
    leecher.wait(&hash, "the pause", |t| t.paused);
    let rows = leecher.s().tracker_rows(&hash, &tr);
    assert!(rows
        .iter()
        .filter(|r| r.kind == super::TrackerRowKind::Tracker)
        .all(|r| r.status == tr.i18n("tracker_paused") && r.seeders.is_none()));
}

/// The housekeeping thread, end to end: a `.torrent` dropped in the watched
/// folder is added - once, with the watched folder's label - and set aside
/// rather than deleted; it downloads into the incomplete folder, and on
/// finishing moves to the save folder with its own directory intact.
#[test]
fn a_watched_torrent_downloads_into_the_incomplete_folder_then_moves() {
    let tracker = Tracker::start();
    let seeder = Live::start("watch-seed");
    let leecher = Live::start("watch-leech");
    let source = folder(&seeder.data().join("dropped"));
    let bytes = make_tracked(&source, TorrentVersion::V1, &tracker.url());
    let hash = seeder.add(bytes.clone(), &seeder.data(), true);
    seeder.wait(&hash, "the seeder to verify", |t| t.progress >= 1.0);

    leecher.cfg.upsert_label(&Label { id: -1, name: "Watched".into(), ..Default::default() });
    let label = leecher.s().label_id("Watched").unwrap();
    let (watch, incomplete) = (leecher.root.join("watch"), leecher.root.join("incomplete"));
    std::fs::create_dir_all(&watch).unwrap();
    for (key, value) in [
        ("watch.enabled", "true".to_string()),
        ("watch.start", "true".to_string()),
        ("watch.path", serde_json::to_string(&watch.to_string_lossy()).unwrap()),
        ("watch.label_id", label.to_string()),
        ("downloads.incomplete_enabled", "true".to_string()),
        ("downloads.incomplete_path", serde_json::to_string(&incomplete.to_string_lossy()).unwrap()),
    ] {
        assert!(leecher.cfg.write_value(key, Some(&value)), "no setting named {key}");
    }
    let session = leecher.session.as_ref().unwrap();
    crate::bittorrent::manager::spawn(session, Arc::new(Configuration::new(leecher.db.clone())));

    std::fs::write(watch.join("dropped.torrent"), &bytes).unwrap();
    std::fs::write(watch.join("notes.txt"), b"not a torrent").unwrap();
    let start = Instant::now();
    while !leecher.s().exists(&hash) {
        assert!(start.elapsed() < PATIENCE, "the watched folder was never read");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(watch.join("dropped.torrent.added").exists(), "the handled file was not set aside");
    assert!(watch.join("notes.txt").exists(), "a file that is not a torrent was touched");
    // Not at once: the engine can list the torrent before the add has
    // recorded what it came with.
    leecher.wait(&hash, "the watched folder's label", |t| t.label_id == Some(label));

    let done = leecher.data().join("dropped");
    let t = leecher.wait(&hash, "the download to move to the save folder", |t| {
        t.progress >= 1.0 && Path::new(&t.save_path) == done
    });
    assert!(!t.paused);
    assert_eq!(tree(&done), tree(&source));
    assert!(tree(&incomplete).is_empty(), "the incomplete folder kept files");
    assert_eq!(leecher.s().torrents(&Default::default()).len(), 1, "added more than once");
}

/// "Move completed downloads": a finished torrent goes to the named folder,
/// wherever it was added.
#[test]
fn a_finished_download_moves_to_the_completed_folder() {
    let tracker = Tracker::start();
    let seeder = Live::start("done-seed");
    let leecher = Live::start("done-leech");
    let source = folder(&seeder.data().join("finished"));
    let bytes = make_tracked(&source, TorrentVersion::V1, &tracker.url());
    let hash = seeder.add(bytes.clone(), &seeder.data(), true);
    seeder.wait(&hash, "the seeder to verify", |t| t.progress >= 1.0);

    let completed = leecher.root.join("completed");
    assert!(leecher.cfg.write_value("move_completed_downloads", Some("true")));
    let path = serde_json::to_string(&completed.to_string_lossy()).unwrap();
    assert!(leecher.cfg.write_value("move_completed_downloads_path", Some(&path)));
    let session = leecher.session.as_ref().unwrap();
    crate::bittorrent::manager::spawn(session, Arc::new(Configuration::new(leecher.db.clone())));

    leecher.add(bytes, &leecher.data().join("downloads"), true);
    let moved = completed.join("finished");
    leecher.wait(&hash, "the move to the completed folder", |t| {
        t.progress >= 1.0 && Path::new(&t.save_path) == moved
    });
    assert_eq!(tree(&moved), tree(&source));
    assert!(tree(&leecher.data().join("downloads")).is_empty(), "files were left behind");
}

/// Streaming a file that is still downloading (what the web player does)
/// waits for the pieces it reads and returns the real bytes, not the zeros of
/// a file not yet written - and a range is exactly that range.
#[test]
fn a_file_streams_while_it_is_still_downloading() {
    let tracker = Tracker::start();
    let seeder = Live::start("stream-seed");
    let leecher = Live::start("stream-leech").with(&[
        ("libtorrent.enable_download_rate_limit", "true"),
        ("libtorrent.download_rate_limit", "32"),
    ]);
    let source = folder(&seeder.data().join("film"));
    let bytes = make_tracked(&source, TorrentVersion::V1, &tracker.url());
    let hash = seeder.add(bytes.clone(), &seeder.data(), true);
    seeder.wait(&hash, "the seeder to verify", |t| t.progress >= 1.0);

    leecher.add(bytes, &leecher.data(), true);
    let b = file_index(&leecher, &hash, "sub/b.bin");
    let mut open = leecher.s().stream_file(&hash, b, Some((1_000, 60_000))).expect("nothing to stream");
    assert_eq!((open.start, open.end, open.file_len, open.name.as_str()), (1_000, 60_000, 70_001, "b.bin"));
    assert!(leecher.status(&hash).progress < 1.0, "finished before the stream began; the test proves nothing");

    let mut got = Vec::new();
    while let Some(chunk) = open.chunks.blocking_recv() {
        got.extend(chunk.expect("the stream failed"));
    }
    let want = std::fs::read(source.join("sub/b.bin")).unwrap();
    assert!(got == want[1_000..=60_000], "the streamed bytes are not the file's");

    // Out of range, or no such file: nothing to stream.
    assert!(leecher.s().stream_file(&hash, b, Some((80_000, 90_000))).is_some_and(|o| o.start == 70_000));
    assert!(leecher.s().stream_file(&hash, 99, None).is_none());
    assert!(leecher.s().stream_file("0000000000000000000000000000000000000000", 0, None).is_none());
}

/// The IP filter is enforced, not just loaded: a seeder whose filter covers
/// the leecher's address refuses it, so nothing is downloaded - and with the
/// filter switched off, the same two sessions transfer.
#[test]
fn an_ip_filter_refuses_the_addresses_it_lists() {
    let tracker = Tracker::start();
    let mut seeder = Live::start("ipfilter-seed");
    let list = seeder.root.join("ipfilter.p2p");
    std::fs::write(&list, "# loopback\nlocal:127.0.0.0-127.255.255.255\n").unwrap();
    let list = serde_json::to_string(&list.to_string_lossy()).unwrap();
    seeder = seeder.with(&[("ipfilter.enabled", "true"), ("ipfilter.file_path", &list)]);
    let leecher = Live::start("ipfilter-leech");

    let source = folder(&seeder.data().join("filtered"));
    let bytes = make_tracked(&source, TorrentVersion::V1, &tracker.url());
    let hash = seeder.add(bytes.clone(), &seeder.data(), true);
    seeder.wait(&hash, "the seeder to verify", |t| t.progress >= 1.0);
    leecher.add(bytes, &leecher.data(), true);
    // Several announce rounds: every one introduces them again.
    std::thread::sleep(Duration::from_secs(3));
    let t = leecher.status(&hash);
    assert_eq!(t.progress, 0.0, "a filtered address was served");
    assert!(seeder.s().peers(&hash).is_empty(), "a filtered address was let in");

    seeder = seeder.with(&[("ipfilter.enabled", "false")]);
    leecher.wait(&hash, "the download once unfiltered", |t| t.progress >= 1.0);
    drop(seeder);
}

/// Create Torrent's "save and add": the file is hashed in the background,
/// written where asked, and the same bytes handed back - which then seed
/// from where they were made.
#[test]
fn a_torrent_created_in_the_background_is_written_and_seeds() {
    let live = Live::start("create");
    let source = folder(&live.data().join("made"));
    let output = live.root.join("made.torrent");
    let (tx, rx) = std::sync::mpsc::channel();
    live.s().create_torrent(
        CreateInput {
            source: source.clone(),
            version: TorrentVersion::Hybrid,
            piece_length: None,
            trackers: vec![],
            comment: String::from("made here"),
            private: false,
        },
        output.clone(),
        move |result| tx.send(result).unwrap(),
    );
    let bytes = rx.recv_timeout(PATIENCE).unwrap().expect("creating failed");
    assert_eq!(std::fs::read(&output).unwrap(), bytes, "the file is not what was handed back");
    let hash = live.add(bytes, &live.data(), true);
    live.wait(&hash, "it to seed from where it was made", |t| t.progress >= 1.0 && t.state == State::Uploading);

    // A source that is not there: an error, and no file.
    let (tx, rx) = std::sync::mpsc::channel();
    let missing = live.root.join("missing.torrent");
    live.s().create_torrent(
        CreateInput {
            source: live.root.join("no-such-folder"),
            version: TorrentVersion::V1,
            piece_length: None,
            trackers: vec![],
            comment: String::new(),
            private: false,
        },
        missing.clone(),
        move |result| tx.send(result).unwrap(),
    );
    assert!(rx.recv_timeout(PATIENCE).unwrap().is_err());
    assert!(!missing.exists());
}

// BitTorrent v2 over a real connection (engine patch 0034): hashes below the
// piece layer worked out from the disk, a hybrid's layers fetched from a live
// v2 peer, and a hybrid whose two halves disagree stopped with a reason.

use librqbit_peer_protocol::HashRequest;

/// A bare BEP 52 peer on loopback: connected to `live` under `info_hash`
/// with the v2 bit set, reading whatever the session sends.
struct TestPeer {
    stream: std::net::TcpStream,
    buf: Vec<u8>,
    pending: Vec<u8>,
    /// The info hash the session's handshake came back under.
    answered_under: librqbit::Id20,
}

impl TestPeer {
    fn connect(live: &Live, info_hash: &str) -> TestPeer {
        TestPeer::connect_with(live, info_hash, true)
    }

    /// With or without BEP 52's bit - which on a hybrid's v1 hash asks for
    /// the connection to be upgraded to v2.
    fn connect_with(live: &Live, info_hash: &str, v2_bit: bool) -> TestPeer {
        use librqbit_peer_protocol::Handshake;
        use std::io::{Read, Write};
        let port = live.s().rq().listen_addr().expect("the session does not listen").port();
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        let id: librqbit::Id20 = info_hash.parse().unwrap();
        let mut hs = Handshake::new(id, librqbit::Id20::new(*b"-XX0001-v2-test-peer"));
        if v2_bit {
            hs.set_supports_v2();
        }
        let mut buf = vec![0u8; 1 << 16];
        let n = hs.serialize_unchecked_len(&mut buf);
        stream.write_all(&buf[..n]).unwrap();
        let mut theirs = [0u8; 68];
        stream.read_exact(&mut theirs).unwrap();
        let (theirs, _) = Handshake::deserialize(&theirs).unwrap();
        assert!(theirs.supports_v2(), "the peer does not say it speaks v2");
        TestPeer { stream, buf, pending: Vec::new(), answered_under: theirs.info_hash }
    }

    fn send(&mut self, message: librqbit_peer_protocol::Message) {
        use std::io::Write;
        let n = message.serialize(&mut self.buf, &Default::default).unwrap();
        self.stream.write_all(&self.buf[..n]).unwrap();
    }

    /// Read messages until `f` makes something of one.
    fn until<T>(&mut self, mut f: impl FnMut(&mut Self, librqbit_peer_protocol::Message) -> Option<T>) -> T {
        use std::io::Read;
        loop {
            if self.pending.len() >= 4 {
                let len = u32::from_be_bytes(self.pending[..4].try_into().unwrap()) as usize + 4;
                if self.pending.len() >= len {
                    let frame: Vec<u8> = self.pending.drain(..len).collect();
                    if let Ok((message, _)) = librqbit_peer_protocol::Message::deserialize(&frame, &[])
                        && let Some(done) = f(self, message)
                    {
                        return done;
                    }
                    continue;
                }
            }
            let n = self.stream.read(&mut self.buf).expect("the peer went quiet");
            assert!(n > 0, "the peer hung up");
            let read = self.buf[..n].to_vec();
            self.pending.extend_from_slice(&read);
        }
    }
}

/// One `hash request` of `live`, and what comes back - the hashes, or `None`
/// for a `hash reject`.
fn ask_for_hashes(live: &Live, info_hash: &str, request: HashRequest) -> Option<Vec<[u8; 32]>> {
    use librqbit_peer_protocol::Message;
    let mut peer = TestPeer::connect(live, info_hash);
    peer.send(Message::HashRequest(request));
    peer.until(|_, message| match message {
        Message::Hashes(h) if h.request == request => Some(Some(h.iter_hashes().collect())),
        Message::HashReject(r) if r == request => Some(None),
        _ => None,
    })
}

/// Ask until answered: what a hybrid serves once its layers are in.
fn hashes_once_there(live: &Live, info_hash: &str, request: HashRequest, what: &str) -> Vec<[u8; 32]> {
    let start = Instant::now();
    loop {
        if let Some(got) = ask_for_hashes(live, info_hash, request) {
            return got;
        }
        assert!(start.elapsed() < PATIENCE, "{what}");
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Which connections to a hybrid are v2 - BEP 52, as libtorrent reads it
/// (engine patch 0035). One under the v2 hash is, and is answered under it;
/// one under the v1 hash with the upgrade bit is upgraded, answered under the
/// v2 hash; one without the bit stays v1. Only on a v2 connection may hash
/// messages be sent - libtorrent drops a peer that sends them on any other.
#[test]
fn a_hybrid_connection_is_v2_by_both_ends_reckoning() {
    use librqbit_peer_protocol::Message;
    let live = Live::start("hybrid-handshakes");
    let source = live.data().join("hs");
    put(&source.join("a.bin"), 9 * 16_384 + 300, 7);
    put(&source.join("b.bin"), 6 * 16_384, 8);
    let bytes = v2_torrent(&source, TorrentVersion::Hybrid, None);
    let meta = crate::bittorrent::v2::parse(&bytes).unwrap().unwrap();
    let v1 = live.add(bytes, &live.data(), true);
    live.wait(&v1, "the data to verify", |t| t.progress >= 1.0);
    let v2: String = meta.info.info_hash_v2[..20].iter().map(|b| format!("{b:02x}")).collect();
    let id = |hex: &str| hex.parse::<librqbit::Id20>().unwrap();

    // Under the v2 hash: let in (patch 0009 matched it, then turned it away),
    // answered under it, and hashes served.
    let mut peer = TestPeer::connect(&live, &v2);
    assert_eq!(peer.answered_under, id(&v2), "not answered under the v2 hash");
    let file = &meta.info.files[0];
    let request = HashRequest {
        pieces_root: file.pieces_root.unwrap(),
        base_layer: 2,
        index: 0,
        length: 4,
        proof_layers: root_level(file.length) - 2 - 1,
    };
    peer.send(Message::HashRequest(request));
    assert!(
        peer.until(|_, m| match m {
            Message::Hashes(h) if h.request == request => Some(true),
            Message::HashReject(r) if r == request => Some(false),
            _ => None,
        }),
        "no hashes under the v2 hash"
    );

    // The v1 hash with the bit: upgraded.
    assert_eq!(TestPeer::connect_with(&live, &v1, true).answered_under, id(&v2), "not upgraded");
    // Without it: v1, and it stays that way.
    assert_eq!(TestPeer::connect_with(&live, &v1, false).answered_under, id(&v1), "upgraded unasked");

    // A v1 torrent has no v2 to upgrade to.
    let plain = live.data().join("p.bin");
    put(&plain, 3 * 16_384, 9);
    let plain = live.add(v2_torrent(&plain, TorrentVersion::V1, None), &live.data(), true);
    live.wait(&plain, "the v1 torrent to verify", |t| t.progress >= 1.0);
    use std::io::{Read, Write};
    let port = live.s().rq().listen_addr().unwrap().port();
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(PATIENCE)).unwrap();
    let mut hs = librqbit_peer_protocol::Handshake::new(id(&plain), librqbit::Id20::new(*b"-XX0001-v2-test-peer"));
    hs.set_supports_v2();
    let mut buf = vec![0u8; 128];
    let n = hs.serialize_unchecked_len(&mut buf);
    s.write_all(&buf[..n]).unwrap();
    let mut theirs = [0u8; 68];
    s.read_exact(&mut theirs).unwrap();
    let (theirs, _) = librqbit_peer_protocol::Handshake::deserialize(&theirs).unwrap();
    assert_eq!(theirs.info_hash, id(&plain));
    assert!(!theirs.supports_v2(), "a v1 torrent says it speaks v2");
}

/// A torrent of `version` at four blocks a piece - so the 16 KiB leaf layer
/// is two layers below the piece layer - announcing to `tracker` if given.
fn v2_torrent(source: &Path, version: TorrentVersion, tracker: Option<&str>) -> Vec<u8> {
    build(&CreateInput {
        source: source.to_path_buf(),
        version,
        piece_length: Some(4 * 16_384),
        trackers: tracker.map(String::from).into_iter().collect(),
        comment: String::new(),
        private: false,
    })
    .unwrap()
}

/// How many layers a file's merkle tree has above its leaves.
fn root_level(length: u64) -> u32 {
    length.div_ceil(16_384).next_power_of_two().ilog2()
}

/// Fix 1: a v2 peer that asks for a piece's 16 KiB block hashes - what a
/// libtorrent peer asks when a piece fails, to find the bad block - gets them,
/// worked out from the piece on our disk, and they prove to the file's
/// `pieces root`. For a v2-only torrent and a hybrid, in every file of a
/// folder (the engine's piece index runs on across files and padding). And a
/// piece that went bad on the disk is refused rather than vouched for.
#[test]
fn a_v2_peer_gets_block_hashes_from_our_disk() {
    use crate::bittorrent::torrent_create::sha256;
    let live = Live::start("v2-leaves");
    for version in [TorrentVersion::V2, TorrentVersion::Hybrid] {
        let name = format!("leaves-{version:?}");
        let source = live.data().join(&name);
        put(&source.join("a.bin"), 9 * 16_384 + 300, 1);
        put(&source.join("b.bin"), 6 * 16_384 + 7, 2);
        let bytes = v2_torrent(&source, version, None);
        let meta = crate::bittorrent::v2::parse(&bytes).unwrap().unwrap();
        let hash = live.add(bytes, &live.data(), true);
        live.wait(&hash, "the data to verify", |t| t.progress >= 1.0);

        for file in &meta.info.files {
            let data = std::fs::read(source.join(file.path())).unwrap();
            let root = file.pieces_root.unwrap();
            for piece in [0, data.len().div_ceil(4 * 16_384) - 1] {
                let request = HashRequest {
                    pieces_root: root,
                    base_layer: 0,
                    index: (piece * 4) as u32,
                    length: 4,
                    proof_layers: root_level(file.length) - 1,
                };
                let got = ask_for_hashes(&live, &hash, request)
                    .unwrap_or_else(|| panic!("{version:?} {}: piece {piece} refused", file.path()));
                let (base, proof) = got.split_at(4);
                let blocks: Vec<[u8; 32]> = data[piece * 4 * 16_384..]
                    .chunks(16_384)
                    .take(4)
                    .map(sha256)
                    .chain(std::iter::repeat([0u8; 32]))
                    .take(4)
                    .collect();
                assert_eq!(base, blocks, "{version:?} {}: not the blocks' hashes", file.path());
                assert!(
                    crate::bittorrent::v2::verify_hashes(base, proof, request.index, &root),
                    "{version:?} {}: piece {piece} does not prove to the root",
                    file.path()
                );
            }
        }

        // One bit flipped on the disk after the check: the engine still
        // counts the piece as had, the hashes say otherwise.
        let a = source.join("a.bin");
        let mut data = std::fs::read(&a).unwrap();
        data[10] ^= 1;
        std::fs::write(&a, &data).unwrap();
        let file = meta.info.files.iter().find(|f| f.path() == "a.bin").unwrap();
        let request = HashRequest {
            pieces_root: file.pieces_root.unwrap(),
            base_layer: 0,
            index: 0,
            length: 4,
            proof_layers: root_level(file.length) - 1,
        };
        assert!(ask_for_hashes(&live, &hash, request).is_none(), "{version:?}: hashes for a bad piece");
    }
}

/// Fix 2: a hybrid that arrives without its `piece layers` - from a magnet
/// link, with or without its v2 hash in it - downloads as before, fetches the
/// layers from the seeder over the BEP 52 hash exchange, and then serves them
/// to the next peer like a hybrid added from its `.torrent`. And keeps them:
/// with the seeder gone, a restart and a recheck still have them.
#[test]
fn a_hybrid_magnet_fetches_its_layers_from_a_v2_peer() {
    use crate::core::utils::percent_encode;
    let tracker = Tracker::start();
    let seeder = Live::start("hybrid-layers-seed");
    let source = seeder.data().join("hybrid-linked");
    put(&source.join("a.bin"), 9 * 16_384 + 300, 3);
    put(&source.join("b.bin"), 6 * 16_384, 4);
    let bytes = v2_torrent(&source, TorrentVersion::Hybrid, Some(&tracker.url()));
    let meta = crate::bittorrent::v2::parse(&bytes).unwrap().unwrap();
    let hash = seeder.add(bytes, &seeder.data(), true);
    let t = seeder.wait(&hash, "the seeder to verify", |t| t.progress >= 1.0);
    let v1_only = seeder.s().magnet_uri(&hash, &t.name);
    let v2: String = meta.info.info_hash_v2.iter().map(|b| format!("{b:02x}")).collect();
    let both = format!("magnet:?xt=urn:btih:{hash}&xt=urn:btmh:1220{v2}&dn=hybrid-linked");

    let file = meta.info.files.iter().find(|f| f.path() == "a.bin").unwrap();
    let root = file.pieces_root.unwrap();
    let request = HashRequest {
        pieces_root: root,
        base_layer: 2,
        index: 0,
        length: 4,
        proof_layers: root_level(file.length) - 2 - 1,
    };
    let pieces: Vec<[u8; 32]> = meta.layout.pieces.iter().filter(|p| p.file_index == 0).map(|p| p.hash).collect();
    let check = |got: Vec<[u8; 32]>, tag: &str| {
        let (base, proof) = got.split_at(4);
        assert_eq!(&base[..3], &pieces[..], "{tag}: not the file's piece hashes");
        assert!(crate::bittorrent::v2::verify_hashes(base, proof, 0, &root), "{tag}: does not prove");
    };

    let mut last = None;
    for (tag, uri) in [("both", both), ("btih", v1_only)] {
        let leecher = Live::start(&format!("hybrid-layers-{tag}"));
        let uri = format!("{uri}&tr={}", percent_encode(tracker.url().as_bytes(), false));
        assert_eq!(leecher.add_magnet(&uri), hash);
        leecher.wait(&hash, "the magnet to download", |t| t.progress >= 1.0);
        assert_eq!(
            tree(&leecher.data().join("hybrid-linked")),
            tree(&source),
            "{tag}: wrong bytes"
        );

        // Its piece layer, asked of the leecher: only there once fetched.
        check(hashes_once_there(&leecher, &hash, request, "the layers never arrived"), tag);
        last = Some(leecher);
    }

    // Kept in its stored .torrent once the pieces it had are checked...
    let mut leecher = last.unwrap();
    let start = Instant::now();
    while !leecher
        .s()
        .find(&hash)
        .and_then(|h| h.metadata.load_full())
        .is_some_and(|m| crate::core::bencode::dict_get(&m.torrent_bytes, b"piece layers").is_some())
    {
        assert!(start.elapsed() < PATIENCE, "the layers were never kept");
        std::thread::sleep(Duration::from_millis(50));
    }
    // ...so with no v2 peer left to ask, a restart and a recheck have them.
    drop(seeder);
    leecher.restart();
    // Seeding, not just complete: progress comes back from the stored
    // bitfield before the torrent is live and taking connections.
    leecher.wait(&hash, "the torrent back after a restart", |t| t.state == State::Uploading);
    check(ask_for_hashes(&leecher, &hash, request).expect("not kept across a restart"), "restart");
    leecher.s().recheck(&hash);
    leecher.wait(&hash, "the recheck", |t| t.state == State::Uploading);
    check(hashes_once_there(&leecher, &hash, request, "not kept across a recheck"), "recheck");
}

/// Fix 3, end to end: a hybrid whose v1 hashes were made from one set of
/// bytes and its v2 hashes from another, with the v1 bytes on the disk. The
/// check finds pieces that pass one half and fail the other; the session
/// pauses the torrent and says why, instead of downloading it forever and
/// dropping every peer that sends a piece.
#[test]
fn a_hybrid_whose_halves_disagree_is_paused_with_the_reason() {
    let live = Live::start("hybrid-halves");
    let (torrent, _, _) = halves_that_disagree(&live);

    // Not `Live::add`: the error can come before the add is announced.
    let events = live.s().subscribe();
    assert!(live.s().add_torrent(
        AddTorrentSource::TorrentFileBytes(torrent),
        AddParams {
            save_path: Some(live.data().to_string_lossy().into_owned()),
            start_torrent: true,
            ..Default::default()
        },
    ));
    let (mut hash, mut reason) = (None, None);
    while hash.is_none() || reason.is_none() {
        match events.recv_timeout(PATIENCE).expect("no add or no error came") {
            SessionEvent::TorrentAdded { hash: added, .. } => hash = Some(added),
            SessionEvent::Error(err) => {
                assert_eq!(err.key, Some("error_hybrid_inconsistent"), "{err:?}");
                assert_eq!(err.args, vec!["x.bin".to_string()]);
                reason = Some(err);
            }
            _ => {}
        }
    }
    let hash = hash.unwrap();
    let t = live.wait(&hash, "the torrent to be paused", |t| {
        matches!(t.state, State::DownloadingPaused | State::UploadingPaused)
    });
    assert!(t.progress < 1.0, "pieces that fail one half were counted as had");
}

/// A one-file hybrid, `x.bin`, whose v1 half was made from one set of bytes
/// and whose v2 half from another, with the v1 bytes in `live`'s save
/// folder: (the torrent with its piece layers, the same without - as a magnet
/// gets it - and the honest torrent the v2 half came from).
fn halves_that_disagree(live: &Live) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    use crate::core::bencode::dict_get;
    let made = live.root.join("made");
    put(&made.join("one/x.bin"), 6 * 16_384, 5);
    put(&made.join("other/x.bin"), 6 * 16_384, 6);
    let one = v2_torrent(&made.join("one/x.bin"), TorrentVersion::Hybrid, None);
    let other = v2_torrent(&made.join("other/x.bin"), TorrentVersion::Hybrid, None);
    let info = dict_get(&one, b"info").unwrap();
    let tree_one = dict_get(info, b"file tree").unwrap();
    let at = tree_one.as_ptr() as usize - info.as_ptr() as usize;
    let tree_other = dict_get(dict_get(&other, b"info").unwrap(), b"file tree").unwrap();
    let spliced = [&info[..at], tree_other, &info[at + tree_one.len()..]].concat();
    let layers = dict_get(&other, b"piece layers").unwrap();
    let with = [b"d4:info".as_slice(), &spliced, b"12:piece layers", layers, b"e"].concat();
    let without = [b"d4:info".as_slice(), &spliced, b"e"].concat();
    std::fs::copy(made.join("one/x.bin"), live.data().join("x.bin")).unwrap();
    (with, without, other)
}

/// Pieces had before the layers came were checked against v1 alone. A hybrid
/// added without layers finishes on its v1 half; then a v2 peer hands it the
/// layers - honest ones, for the v2 half it has, which describe other data.
/// Every piece it already had is read back, fails v2, and the torrent is
/// paused with the reason, as if a piece had been caught live.
#[test]
fn pieces_had_before_the_layers_came_are_checked_against_them() {
    use librqbit_peer_protocol::Message;
    use librqbit_peer_protocol::extended::{ExtendedMessage, handshake::ExtendedHandshake};
    let live = Live::start("hybrid-late-layers");
    let (_, without, other) = halves_that_disagree(&live);
    let hash = live.add(without, &live.data(), true);
    live.wait(&hash, "the v1 half to verify", |t| t.progress >= 1.0);

    // What an honest peer with the v2 half would answer.
    let mut opts = librqbit::AddTorrentOptions::default();
    crate::bittorrent::v2::apply(other.into(), &mut opts).unwrap();
    let honest = opts.hash_provider.expect("a hybrid with layers serves them");

    let events = live.s().subscribe();
    let mut peer = TestPeer::connect(&live, &hash);
    peer.send(Message::Extended(ExtendedMessage::Handshake(ExtendedHandshake::new())));
    // The whole layer of a one-file torrent is one request.
    peer.until(|peer, message| match message {
        Message::HashRequest(r) => {
            let hashes = honest.hashes_for(&r).expect("asked for something an honest peer cannot answer");
            let flat = hashes.as_flattened().to_vec();
            peer.send(Message::Hashes(librqbit_peer_protocol::Hashes {
                request: r,
                hashes: flat.as_slice().into(),
            }));
            Some(())
        }
        _ => None,
    });
    let t = live.wait(&hash, "the torrent to be paused", |t| {
        matches!(t.state, State::DownloadingPaused | State::UploadingPaused)
    });
    assert!(t.paused);
    let start = Instant::now();
    loop {
        match events.recv_timeout(PATIENCE).expect("no error came") {
            SessionEvent::Error(err) if err.key == Some("error_hybrid_inconsistent") => {
                assert_eq!(err.args, vec!["x.bin".to_string()]);
                break;
            }
            _ => assert!(start.elapsed() < PATIENCE, "no error came"),
        }
    }
}

/// Patch 0034 against libtorrent 2.0.11, both ways, over loopback. libtorrent
/// makes and seeds a hybrid itself, with its own pad files and layout, and
/// NanoTorrent adds the magnet - once with both hashes, once with only the
/// v1 one - downloads, and fetches the piece layers from libtorrent. First
/// as if behind NAT, with the tracker never handing out its address, so it
/// gets them over connections it opened itself - which libtorrent upgrades
/// to v2 by answering under the v2 hash (patch 0035); then reachable,
/// with libtorrent connecting in as well. Then a
/// fresh libtorrent with only the magnet and this NanoTorrent downloads from
/// it - asking it for the piece layers, which it answers with the ones it
/// fetched - and must finish with every byte right and its v2 tree of each
/// file complete and verified.
///
/// Driven by `tools/libtorrent-hybrid-peer.py`, whose doc says how to run it.
/// With `RUST_LOG=librqbit=trace` and `--nocapture` the hash messages both
/// ways show in the log; libtorrent's own build logs none.
#[test]
#[ignore = "needs tools/libtorrent-hybrid-peer.py running: see the doc"]
fn a_hybrid_magnet_trades_layers_with_libtorrent() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .with_writer(std::io::stderr)
        .try_init();
    let dir = PathBuf::from(std::env::var("NT_LT_DIR").expect("NT_LT_DIR: the libtorrent script's folder"));
    let read_when_there = |name: &str| {
        let start = Instant::now();
        loop {
            if let Ok(got) = std::fs::read(dir.join(name))
                && !got.is_empty()
            {
                return got;
            }
            assert!(start.elapsed() < PATIENCE * 4, "{name} never appeared");
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    let magnet = String::from_utf8(read_when_there("magnet")).unwrap();
    let torrent = read_when_there("x.torrent");
    // Magnets carry no peers the engine reads: both ends meet at a tracker.
    let tracker = Tracker::start();
    std::fs::write(dir.join("tracker"), tracker.url()).unwrap();
    let tr = format!("&tr={}", crate::core::utils::percent_encode(tracker.url().as_bytes(), false));
    let meta = crate::bittorrent::v2::parse(&torrent).unwrap().unwrap();
    let v1 = librqbit::Id20::new(crate::bittorrent::torrent_create::sha1(&meta.info.info_bytes)).as_string();
    let file = meta.info.files.iter().find(|f| f.path().ends_with("a.bin")).unwrap();
    let root = file.pieces_root.unwrap();
    let request = HashRequest {
        pieces_root: root,
        base_layer: 2,
        index: 0,
        length: 4,
        proof_layers: root_level(file.length) - 2 - 1,
    };
    let pieces: Vec<[u8; 32]> = meta.layout.pieces.iter().filter(|p| p.file_index == 0).map(|p| p.hash).collect();

    let btih = format!("magnet:?xt=urn:btih:{v1}&dn=hybrid-lt");
    let mut last = None;
    let mut behind_nat = Vec::new();
    for (tag, uri, nat) in [
        ("nat-both", magnet.clone(), true),
        ("nat-btih", btih.clone(), true),
        ("both", magnet.clone(), false),
        ("btih", btih.clone(), false),
    ] {
        let leecher = Live::start(&format!("lt-{tag}"));
        let port = leecher.s().rq().listen_addr().unwrap().port();
        if nat {
            tracker.hide(port);
            behind_nat.push(port);
        }
        assert_eq!(leecher.add_magnet(&format!("{uri}{tr}")), v1, "{tag}");
        if !nat {
            std::fs::write(dir.join(format!("{tag}.port")), port.to_string()).unwrap();
        }
        leecher.wait(&v1, "the download from libtorrent", |t| t.progress >= 1.0);
        for name in ["a.bin", "b.bin"] {
            assert!(
                std::fs::read(leecher.data().join("hybrid-lt").join(name)).unwrap()
                    == std::fs::read(dir.join("seed/hybrid-lt").join(name)).unwrap(),
                "{tag}: {name} differs"
            );
        }
        let got = hashes_once_there(&leecher, &v1, request, &format!("{tag}: no layers from libtorrent"));
        let (base, proof) = got.split_at(4);
        assert_eq!(&base[..3], &pieces[..], "{tag}: not libtorrent's piece hashes");
        assert!(crate::bittorrent::v2::verify_hashes(base, proof, 0, &root), "{tag}: does not prove");
        last = Some(leecher);
    }

    // The second leecher, layers kept, is what libtorrent now downloads from.
    let leecher = last.unwrap();
    let start = Instant::now();
    while !leecher
        .s()
        .find(&v1)
        .and_then(|h| h.metadata.load_full())
        .is_some_and(|m| crate::core::bencode::dict_get(&m.torrent_bytes, b"piece layers").is_some())
    {
        assert!(start.elapsed() < PATIENCE, "the layers were never kept");
        std::thread::sleep(Duration::from_millis(50));
    }
    let port = leecher.s().rq().listen_addr().unwrap().port();
    std::fs::write(dir.join("serve.port"), port.to_string()).unwrap();
    let result: serde_json::Value = serde_json::from_slice(&{
        let start = Instant::now();
        loop {
            if let Ok(got) = std::fs::read(dir.join("lt2.json")) {
                break got;
            }
            assert!(start.elapsed() < Duration::from_secs(150), "libtorrent never reported");
            std::thread::sleep(Duration::from_millis(500));
        }
    })
    .unwrap();
    assert_eq!(result["complete"], true, "libtorrent did not finish from NanoTorrent: {result}");
    assert_eq!(result["bytes_equal"], true, "{result}");
    assert_eq!(result["v2_verified"], true, "libtorrent's v2 trees are not complete and verified: {result}");

    // And the ones "behind NAT" really were: libtorrent never connected to them.
    let outgoing = std::fs::read_to_string(dir.join("lt-outgoing.txt")).unwrap_or_default();
    for port in behind_nat {
        assert!(
            !outgoing.lines().any(|l| l.trim() == port.to_string()),
            "libtorrent reached {port}, which was meant to be behind NAT"
        );
    }
}

/// PEX passes on the peers that connected to us, at the port each said in
/// its extended handshake it listens on - as libtorrent does - not only the
/// ones we dialled (patch 0037). A client others can reach has mostly the
/// former, so before this its PEX said next to nothing: the swarm lab's two
/// libtorrents, each told only of NanoTorrent, never found each other. And
/// never the recipient's own address.
#[test]
fn pex_passes_on_peers_that_connected_to_us() {
    use librqbit_peer_protocol::Message;
    use librqbit_peer_protocol::extended::ExtendedMessage;
    use librqbit_peer_protocol::extended::handshake::ExtendedHandshake;
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .with_test_writer()
        .try_init();
    let live = Live::start("pex-incoming");
    let source = live.data().join("pex");
    put(&source.join("a.bin"), 200_000, 3);
    let hash = live.add(v2_torrent(&source, TorrentVersion::Hybrid, None), &live.data(), true);
    live.wait(&hash, "the data to verify", |t| t.progress >= 1.0);

    let listens = std::net::SocketAddr::from(([127, 0, 0, 1], 40_037));
    let mut first = TestPeer::connect(&live, &hash);
    first.send(Message::Extended(ExtendedMessage::Handshake(ExtendedHandshake {
        p: Some(listens.port().into()),
        ..ExtendedHandshake::new()
    })));
    let itself = std::net::SocketAddr::from(([127, 0, 0, 1], 40_038));
    let mut second = TestPeer::connect(&live, &hash);
    second.send(Message::Extended(ExtendedMessage::Handshake(ExtendedHandshake {
        p: Some(itself.port().into()),
        ..ExtendedHandshake::new()
    })));

    // The first PEX message goes out ten seconds into a connection, and a
    // peer that says nothing for ten is dropped: keep-alives meanwhile.
    for peer in [&first, &second] {
        let mut stream = peer.stream.try_clone().unwrap();
        std::thread::spawn(move || {
            use std::io::Write;
            while stream.write_all(&[0, 0, 0, 0]).is_ok() {
                std::thread::sleep(Duration::from_secs(3));
            }
        });
    }
    let deadline = Instant::now() + PATIENCE;
    second.until(|_, message| {
        assert!(Instant::now() < deadline, "no PEX naming {listens} in {PATIENCE:?}");
        match message {
            Message::Extended(ExtendedMessage::UtPex(pex)) => {
                assert!(!pex.added_peers().any(|p| p.addr == itself), "a peer was told of itself");
                pex.added_peers().any(|p| p.addr == listens).then_some(())
            }
            _ => None,
        }
    });
    drop(first);
}

/// A hybrid with incoming encryption required lets in an encrypted peer from
/// its v2 swarm: MSE is keyed on the hash the connection is for, the v2 one
/// truncated to 20 bytes in that swarm (as libtorrent does), and the
/// responder used to try only the v1 hashes - so such a peer was dropped
/// before its handshake was read (patch 0038).
#[test]
fn an_encrypted_peer_from_a_hybrids_v2_swarm_gets_in() {
    use librqbit::StreamTransform;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let live = Live::start("mse-v2").with(&[("libtorrent.require_incoming_encryption", "true")]);
    let source = live.data().join("mse-v2");
    put(&source.join("a.bin"), 100_000, 4);
    let bytes = v2_torrent(&source, TorrentVersion::Hybrid, None);
    let meta = crate::bittorrent::v2::parse(&bytes).unwrap().unwrap();
    let hash = live.add(bytes, &live.data(), true);
    live.wait(&hash, "the data to verify", |t| t.progress >= 1.0);
    let port = live.s().rq().listen_addr().expect("the session does not listen").port();

    for (swarm, key) in [("v1", hash.parse::<librqbit::Id20>().unwrap().0), ("v2", meta.info.info_hash_v2[..20].try_into().unwrap())] {
        let answered = tokio::runtime::Runtime::new().unwrap().block_on(async {
            let stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let addr = stream.peer_addr().unwrap();
            let (r, w) = stream.into_split();
            let (mut r, mut w) = tokio::time::timeout(
                PATIENCE,
                crate::bittorrent::mse::MseTransform.transform(addr, librqbit::Id20::new(key), Box::new(r), Box::new(w)),
            )
            .await
            .expect("the MSE handshake hung")
            .unwrap_or_else(|e| panic!("{swarm}: no MSE handshake: {e:#}"));
            let hs = librqbit_peer_protocol::Handshake::new(librqbit::Id20::new(key), librqbit::Id20::new(*b"-XX0001-mse-v2-peer!"));
            let mut buf = vec![0u8; 68];
            let n = hs.serialize_unchecked_len(&mut buf);
            w.write_all(&buf[..n]).await.unwrap();
            w.flush().await.unwrap();
            let mut theirs = [0u8; 68];
            tokio::time::timeout(PATIENCE, r.read_exact(&mut theirs)).await.expect("no handshake back").is_ok()
        });
        assert!(answered, "{swarm}: an encrypted peer of the hybrid's {swarm} swarm was dropped");
    }
}

/// A speed limit under one block (16 KiB) per second slows a transfer rather
/// than stopping it, both ways - the engine used to drop every peer it asked
/// for a block, because the limiter refused a request bigger than a second's
/// worth (vendor patch 0041). A 4 KiB/s download, from a seeder whose own
/// upload limit is 4 KiB/s: the peer connects, and data arrives.
#[test]
fn limits_under_one_block_slow_a_transfer_rather_than_stop_it() {
    let seeder = Live::start("limit-seed").with(&[
        ("libtorrent.enable_upload_rate_limit", "true"),
        ("libtorrent.upload_rate_limit", "4"),
    ]);
    let source = folder(&seeder.data().join("limited"));
    let (hash, _tracker, peer) = slow_peer("limit-peer", &seeder, &source);
    let start = Instant::now();
    loop {
        let got = peer.s().peers(&hash).iter().map(|p| p.fetched_bytes).sum::<u64>();
        if got > 0 {
            break;
        }
        assert!(start.elapsed() < PATIENCE, "nothing arrived under the limits: the peers were dropped");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!seeder.s().peers(&hash).is_empty(), "the seeder lists the downloader");
}

