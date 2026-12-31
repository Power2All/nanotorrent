//! Both HTTP APIs, route by route, through the router the server itself uses
//! ([`super::make_app`]) over a real session that talks to nobody (see
//! `live_tests::isolate`). In process: no listener, no port, no browser.
//!
//! Plain `#[test]`s that start their own actix system after the session is up:
//! the session runs its own runtime, and starting that from inside the one
//! `#[actix_web::test]` provides is not allowed.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use actix_web::dev::{Service, ServiceResponse};
use actix_web::http::StatusCode;
use actix_web::test::{self, TestRequest};
use actix_web::web;
use base64::Engine;
use serde_json::{Value, json};

use super::auth::{Attempts, Credentials, Limits};
use super::{AppState, make_app, qbt};
use crate::bittorrent::session::Session;
use crate::bittorrent::session::live_tests::{Live, folder, make};
use crate::bittorrent::torrent_create::TorrentVersion;
use crate::core::configuration::Configuration;
use crate::core::environment::Environment;

const USER: &str = "u";
const PASS: &str = "pw";

fn state(live: &Live) -> web::Data<AppState> {
    let session = live.session.clone().unwrap();
    web::Data::new(AppState {
        errors: Arc::new(std::sync::Mutex::new(session.subscribe())),
        session,
        cfg: Arc::new(Configuration::new(live.db.clone())),
        env: Arc::new(Environment::at(live.root.join("profile"))),
        stream_tokens: Arc::default(),
        geoip: crate::core::geoip::GeoIp::new(),
    })
}

async fn app(
    state: web::Data<AppState>,
    qbt_api: bool,
) -> impl Service<actix_http::Request, Response = ServiceResponse, Error = actix_web::Error> {
    let creds = Credentials { username: USER.into(), password_hash: Credentials::hash_password(PASS).unwrap() };
    test::init_service(make_app(
        state,
        web::Data::new(creds),
        web::Data::new(Attempts::new(Limits::default())),
        qbt_api.then(|| web::Data::new(qbt::Sids::default())),
        1 << 20,
    ))
    .await
}

fn basic() -> (&'static str, String) {
    let pair = base64::engine::general_purpose::STANDARD.encode(format!("{USER}:{PASS}"));
    ("Authorization", format!("Basic {pair}"))
}

/// Status and body, the body as JSON when it is JSON and as a string otherwise.
async fn send<S>(app: &S, req: TestRequest) -> (StatusCode, Value)
where
    S: Service<actix_http::Request, Response = ServiceResponse, Error = actix_web::Error>,
{
    let res = test::call_service(app, req.to_request()).await;
    let status = res.status();
    let body = test::read_body(res).await;
    let value = serde_json::from_slice(&body).unwrap_or_else(|_| Value::from(String::from_utf8_lossy(&body)));
    (status, value)
}

fn get(uri: &str) -> TestRequest {
    TestRequest::get().uri(uri).insert_header(basic())
}

fn post(uri: &str, body: Value) -> TestRequest {
    TestRequest::post().uri(uri).insert_header(basic()).set_json(body)
}

/// Wait, off the async side, for something the engine does in its own time.
fn eventually(what: &str, done: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// The index and bytes of `a.bin` in a seeded [`folder`].
fn file_a(files: &Value, root: &Path) -> (usize, Vec<u8>) {
    let row = files["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"].as_str().unwrap().ends_with("a.bin"))
        .expect("a.bin is in the torrent");
    (row["index"].as_u64().unwrap() as usize, std::fs::read(root.join("a.bin")).unwrap())
}

/// Send a request that makes the engine forget the torrent and add it again -
/// a tracker change, a move, a recheck - and wait for the new one: until it
/// is back, its hash is unknown and the next call would 404.
async fn readd<S>(app: &S, session: &Arc<Session>, hash: &str, req: TestRequest) -> (StatusCode, Value)
where
    S: Service<actix_http::Request, Response = ServiceResponse, Error = actix_web::Error>,
{
    let before = session.engine_id(hash);
    let reply = send(app, req).await;
    let (s, h) = (session.clone(), hash.to_owned());
    web::block(move || eventually("the re-add", || s.engine_id(&h).is_some_and(|id| Some(id) != before)))
        .await
        .unwrap();
    reply
}

#[test]
fn the_web_api_answers_every_route_over_a_real_session() {
    let live = Live::start("webapi");
    let source = folder(&live.data().join("set"));
    let hash = live.seed(&source, TorrentVersion::V1);
    let other = folder(&live.root.join("other"));
    std::fs::write(other.join("marker"), b"different content, different hash").unwrap();
    let other_bytes = make(&other, TorrentVersion::V1);
    let session = live.session.clone().unwrap();
    let st = state(&live);

    actix_web::rt::System::new().block_on(async {
        let app = app(st.clone(), false).await;
        let t = |rest: &str| format!("/api/torrents/{hash}{rest}");

        // The door.
        let (status, _) = send(&app, TestRequest::get().uri("/api/session")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "no password, no API");
        let (status, _) = send(&app, TestRequest::get().uri("/")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "nor the page");

        // The page and the session.
        let res = test::call_service(&app, get("/").to_request()).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert!(res.headers().get("Content-Type").unwrap().to_str().unwrap().starts_with("text/html"));
        assert_eq!(res.headers().get("X-Content-Type-Options").unwrap(), "nosniff");
        assert!(String::from_utf8_lossy(&test::read_body(res).await).contains("<title>NanoTorrent</title>"));
        assert_eq!(send(&app, get("/favicon.ico")).await.0, StatusCode::OK);

        let (status, info) = send(&app, get("/api/session")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(info["torrents"], 1);
        assert_eq!(info["version"], env!("CARGO_PKG_VERSION"));
        let (_, list) = send(&app, get("/api/torrents")).await;
        assert_eq!(list[0]["info_hash"], hash.as_str());
        assert_eq!(list[0]["name"], "set");
        assert_eq!(send(&app, get("/api/errors")).await.0, StatusCode::OK);
        // An event stream never ends, so only its head is read.
        let res = test::call_service(&app, get("/api/events").to_request()).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers().get("Content-Type").unwrap(), "text/event-stream");
        drop(res);

        // One torrent's views.
        let (status, files) = send(&app, get(&t("/files"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(files["files"].as_array().unwrap().len(), 3);
        assert!(send(&app, get(&t("/peers"))).await.1.is_array());
        let (_, magnet) = send(&app, get(&t("/magnet"))).await;
        assert!(magnet.to_string().contains(&hash), "{magnet}");
        let (status, _) = send(&app, get("/api/torrents/0000000000000000000000000000000000000000/files")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "an unknown hash is not an empty torrent");

        // Streaming: a range, a HEAD, a range past the end, and a token in
        // place of the password.
        let (a, bytes) = file_a(&files, &source);
        let stream = t(&format!("/files/{a}/stream"));
        let res = test::call_service(&app, get(&stream).insert_header(("Range", "bytes=10-19")).to_request()).await;
        assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(res.headers().get("Content-Range").unwrap(), format!("bytes 10-19/{}", bytes.len()).as_str());
        assert_eq!(test::read_body(res).await.as_ref(), &bytes[10..20]);
        let res = test::call_service(&app, TestRequest::default().method(actix_web::http::Method::HEAD).uri(&stream).insert_header(basic()).to_request()).await;
        assert_eq!(res.headers().get("Content-Length").unwrap(), bytes.len().to_string().as_str());
        let res = test::call_service(&app, get(&stream).insert_header(("Range", "bytes=999999-")).to_request()).await;
        assert_eq!(res.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        let token = st.stream_tokens.issue(&hash, a).unwrap();
        let res = test::call_service(&app, TestRequest::get().uri(&format!("{stream}?token={token}")).to_request()).await;
        assert_eq!(res.status(), StatusCode::OK, "the token opens its own file");
        assert_eq!(test::read_body(res).await.as_ref(), bytes.as_slice());
        let wrong = t(&format!("/files/{}/stream?token={token}", (a + 1) % 3));
        assert_eq!(send(&app, TestRequest::get().uri(&wrong)).await.0, StatusCode::UNAUTHORIZED, "and no other");

        // Trackers.
        let tracker = "http://127.0.0.1:9/announce";
        let moved = "http://127.0.0.1:9/moved";
        assert!(readd(&app, &session, &hash, post(&t("/trackers"), json!({ "url": tracker }))).await.0.is_success());
        let (_, trackers) = send(&app, get(&t("/trackers"))).await;
        assert!(trackers.to_string().contains(tracker), "{trackers}");
        let edit = readd(&app, &session, &hash, post(&t("/trackers/edit"), json!({ "url": moved, "from": tracker }))).await;
        assert!(edit.0.is_success(), "{edit:?}");
        assert!(send(&app, get(&t("/trackers"))).await.1.to_string().contains(moved));
        assert!(readd(&app, &session, &hash, post(&t("/trackers/remove"), json!({ "url": moved }))).await.0.is_success());
        assert!(!send(&app, get(&t("/trackers"))).await.1.to_string().contains(moved));

        // Tags, limits, queue, file priority.
        assert!(send(&app, post(&t("/tags"), json!({ "tags": ["alpha"] }))).await.0.is_success());
        assert!(send(&app, get(&t("/tags"))).await.1.to_string().contains("alpha"));
        let limits = send(&app, post(&t("/limits"), json!({ "ratio": 2.0, "seed_minutes": null }))).await;
        assert!(limits.0.is_success(), "{limits:?}");
        assert_eq!(send(&app, post(&t("/queue"), json!({ "to": "top" }))).await.0, StatusCode::NO_CONTENT);
        assert_eq!(send(&app, post(&t("/queue"), json!({ "to": "sideways" }))).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(send(&app, post(&t("/reannounce"), json!({}))).await.0, StatusCode::NO_CONTENT);
        let prio = send(&app, post(&t("/files"), json!({ "index": a, "priority": 2 }))).await;
        assert!(prio.0.is_success(), "{prio:?}");
        let (status, _) = send(&app, post(&t("/files"), json!({ "index": a, "priority": 99 }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "a priority out of range");

        // Pause and resume, seen through the list.
        let paused = |want: bool| {
            let session = session.clone();
            let hash = hash.clone();
            move || session.torrents(&Default::default()).iter().any(|t| t.info_hash == hash && t.paused == want)
        };
        assert_eq!(send(&app, post(&t("/pause"), json!({}))).await.0, StatusCode::NO_CONTENT);
        web::block({ let p = paused(true); move || eventually("the pause", p) }).await.unwrap();
        assert_eq!(send(&app, post(&t("/resume"), json!({}))).await.0, StatusCode::NO_CONTENT);
        web::block({ let p = paused(false); move || eventually("the resume", p) }).await.unwrap();

        // Rename and move.
        assert_eq!(send(&app, get(&t("/rename"))).await.0, StatusCode::OK);
        let (status, _) = send(&app, post(&t("/rename"), json!({ "name": "../escape", "folder": true }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "a folder name with a path in it");
        let (status, rename) = send(&app, post(&t("/rename"), json!({ "name": "renamed", "folder": true }))).await;
        assert_eq!((status, &rename["folder_error"]), (StatusCode::OK, &Value::Null), "{rename}");
        assert!(live.data().join("renamed/a.bin").exists(), "the folder on disk follows the name");
        assert_eq!(session.torrents(&Default::default())[0].name, "renamed");
        let to = live.root.join("moved");
        std::fs::create_dir_all(&to).unwrap();
        let moved = readd(&app, &session, &hash, post(&t("/location"), json!({ "path": to.to_string_lossy() }))).await;
        assert!(moved.0.is_success(), "{moved:?}");

        // Inspect and add a second torrent, then remove it with its files.
        let (status, inspected) = send(&app, post("/api/torrents/inspect", json!({ "torrent_file": b64(&other_bytes) }))).await;
        assert_eq!(status, StatusCode::OK);
        assert!(inspected.to_string().contains("marker"), "{inspected}");
        let (status, _) = send(&app, post("/api/torrents/inspect", json!({ "torrent_file": b64(b"not a torrent") }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let saved = live.root.join("saved");
        let add = json!({ "torrent_file": b64(&other_bytes), "save_path": saved.to_string_lossy(), "start": false });
        let (status, added) = send(&app, post("/api/torrents", add)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{added}");
        let s = session.clone();
        web::block(move || eventually("the second torrent", || s.torrents(&Default::default()).len() == 2)).await.unwrap();
        let second = session.torrents(&Default::default()).into_iter().find(|t| t.info_hash != hash).unwrap().info_hash;
        let res = TestRequest::delete().uri(&format!("/api/torrents/{second}?delete_files=true")).insert_header(basic());
        assert!(send(&app, res).await.0.is_success());
        let s = session.clone();
        web::block(move || eventually("the removal", || s.torrents(&Default::default()).len() == 1)).await.unwrap();

        // Speed, settings.
        assert!(send(&app, post("/api/speed/alt", json!({ "enabled": true }))).await.0.is_success());
        assert_eq!(send(&app, get("/api/session")).await.1["alt_speed"], true);
        let (status, settings) = send(&app, get("/api/settings")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(settings.to_string().contains("confirm-remove"));
        let (status, set) = send(&app, post("/api/settings", json!({ "name": "confirm-remove", "value": "false" }))).await;
        assert_eq!((status, set["value"].as_str()), (StatusCode::OK, Some("false")));
        let (status, _) = send(&app, post("/api/settings", json!({ "name": "no-such-setting", "value": "1" }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = send(&app, post("/api/settings", json!({ "name": "low-disk-limit", "value": "900" }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "outside the setting's range");
        let (status, applied) = send(&app, post("/api/settings/apply", json!({}))).await;
        assert_eq!((status, applied["applied"].as_bool()), (StatusCode::OK, Some(true)));

        // The save-path browser.
        assert_eq!(send(&app, get("/api/fs/roots")).await.0, StatusCode::OK);
        let root = live.root.to_string_lossy().into_owned();
        let (status, listing) = send(&app, get(&format!("/api/fs/list?path={}", urlencode(&root)))).await;
        assert_eq!(status, StatusCode::OK);
        assert!(listing.to_string().contains("moved"), "{listing}");
        let made = live.root.join("made");
        assert!(send(&app, post("/api/fs/mkdir", json!({ "path": made.to_string_lossy() }))).await.0.is_success());
        assert!(made.is_dir());
        let (status, _) = send(&app, post("/api/fs/mkdir", json!({ "path": "relative" }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(send(&app, get(&format!("/api/fs/free?path={}", urlencode(&root)))).await.0, StatusCode::OK);

        // Plugins and search, whatever plugins the process happens to have:
        // the shapes and the refusals, not the contents.
        assert!(send(&app, get("/api/plugins")).await.1.is_array());
        assert_eq!(send(&app, get("/api/plugins/file-menu")).await.0, StatusCode::OK);
        assert_eq!(send(&app, get(&format!("/api/plugins/details/{hash}"))).await.0, StatusCode::OK);
        assert!(send(&app, get("/api/search/engines")).await.1.is_array());
        assert_eq!(send(&app, get("/api/plugins/no-such-plugin")).await.0, StatusCode::NOT_FOUND);
        let event = post("/api/plugins/no-such-plugin/event", json!({ "kind": "row", "id": "x" }));
        assert_eq!(send(&app, event).await.0, StatusCode::NOT_FOUND);
        let event = post("/api/plugins/no-such-plugin/event", json!({ "kind": "invented" }));
        assert_eq!(send(&app, event).await.0, StatusCode::BAD_REQUEST, "only events a window could raise");
        assert_eq!(send(&app, get("/api/search/18446744073709551615")).await.0, StatusCode::NOT_FOUND);
        let search = post("/api/search", json!({ "query": "x", "engine": "no-such-plugin" }));
        assert_eq!(send(&app, search).await.0, StatusCode::NOT_FOUND);
        assert!(send(&app, post("/api/plugins/install", json!({}))).await.0.is_client_error());

        // A write from another site's page is refused before it lands.
        let cross = post(&t("/pause"), json!({})).insert_header(("Origin", "https://evil.example"));
        assert_eq!(send(&app, cross).await.0, StatusCode::FORBIDDEN);

        // And gone.
        let res = TestRequest::delete().uri(&t("")).insert_header(basic());
        assert!(send(&app, res).await.0.is_success());
        let s = session.clone();
        web::block(move || eventually("the last removal", || s.torrents(&Default::default()).is_empty())).await.unwrap();
        let kept = [live.data().join("renamed/a.bin"), to.join("renamed/a.bin")];
        assert!(kept.iter().any(|p| p.exists()), "removed without delete_files keeps the data");
    });
}

#[test]
fn the_qbittorrent_api_answers_every_action_over_a_real_session() {
    let live = Live::start("qbtapi");
    let source = folder(&live.data().join("set"));
    let hash = live.seed(&source, TorrentVersion::V1);
    let other = folder(&live.root.join("other"));
    std::fs::write(other.join("marker"), b"different content, different hash").unwrap();
    let other_bytes = make(&other, TorrentVersion::V1);
    let session = live.session.clone().unwrap();
    let st = state(&live);

    actix_web::rt::System::new().block_on(async {
        let app = app(st.clone(), true).await;

        // Log in the way qBittorrent clients do, and keep the cookie.
        let login = |pass: &str| {
            TestRequest::post()
                .uri("/api/v2/auth/login")
                .insert_header(("Content-Type", "application/x-www-form-urlencoded"))
                .set_payload(format!("username={USER}&password={pass}"))
        };
        let res = test::call_service(&app, login(PASS).to_request()).await;
        let sid = res.headers().get("Set-Cookie").unwrap().to_str().unwrap().split(';').next().unwrap().to_owned();
        let cookie = move |req: TestRequest| req.insert_header(("Cookie", sid.clone()));
        let q = |action: &str| cookie(TestRequest::get().uri(&format!("/api/v2/{action}")));
        let w = |action: &str, form: &str| {
            cookie(TestRequest::post().uri(&format!("/api/v2/{action}")))
                .insert_header(("Content-Type", "application/x-www-form-urlencoded"))
                .set_payload(form.to_owned())
        };
        let ok = |reply: (StatusCode, Value)| assert_eq!(reply.0, StatusCode::OK, "{reply:?}");

        // Reads.
        assert_eq!(send(&app, q("app/version")).await.1, super::qbt::APP_VERSION);
        ok(send(&app, q("app/webapiVersion")).await);
        assert!(send(&app, q("app/buildInfo")).await.1["libtorrent"].as_str().unwrap().contains("librqbit"));
        assert!(send(&app, q("app/preferences")).await.1.is_object());
        ok(send(&app, q("app/defaultSavePath")).await);
        assert!(send(&app, q("transfer/info")).await.1.is_object());
        assert_eq!(send(&app, q("transfer/speedLimitsMode")).await.1, 0);
        ok(send(&app, q("transfer/downloadLimit")).await);
        ok(send(&app, q("transfer/uploadLimit")).await);
        let (_, info) = send(&app, q("torrents/info")).await;
        assert_eq!(info[0]["hash"], hash.as_str());
        assert_eq!(info[0]["state"], "stalledUP", "{info}");
        let one = |action: &str| q(&format!("torrents/{action}?hash={hash}"));
        assert!(send(&app, one("properties")).await.1.is_object());
        assert!(send(&app, one("trackers")).await.1.is_array());
        assert_eq!(send(&app, one("files")).await.1.as_array().unwrap().len(), 3);
        assert_eq!(send(&app, q("torrents/properties?hash=00")).await.0, StatusCode::NOT_FOUND);
        assert!(send(&app, q("torrents/categories")).await.1.is_object());
        assert!(send(&app, q("torrents/tags")).await.1.is_array());
        assert!(send(&app, q("sync/maindata?rid=0")).await.1["torrents"].is_object());
        let (status, peers) = send(&app, q(&format!("sync/torrentPeers?hash={hash}&rid=4"))).await;
        assert_eq!(status, StatusCode::OK, "{peers}");
        assert_eq!((peers["rid"].as_u64(), peers["full_update"].as_bool()), (Some(5), Some(true)), "{peers}");
        assert!(peers["peers"].is_object(), "{peers}");
        assert_eq!(send(&app, q("sync/torrentPeers?hash=00")).await.0, StatusCode::NOT_FOUND);

        // Not a read, and not reachable as one: a GET of a write changes nothing.
        assert_eq!(send(&app, q(&format!("torrents/delete?hashes={hash}"))).await.0, StatusCode::METHOD_NOT_ALLOWED);
        assert!(session.exists(&hash));
        assert_eq!(send(&app, w("torrents/noSuchAction", "")).await.0, StatusCode::NOT_FOUND);
        let delete = cookie(TestRequest::delete().uri("/api/v2/torrents/info"));
        assert_eq!(send(&app, delete).await.0, StatusCode::METHOD_NOT_ALLOWED);

        // Speed mode.
        ok(send(&app, w("transfer/toggleSpeedLimitsMode", "")).await);
        assert_eq!(send(&app, q("transfer/speedLimitsMode")).await.1, 1);
        ok(send(&app, w("transfer/setSpeedLimitsMode", "mode=0")).await);
        assert_eq!(send(&app, q("transfer/speedLimitsMode")).await.1, 0);
        ok(send(&app, w("app/setPreferences", "json={}")).await);

        // Categories and tags.
        let saved = live.root.join("saved");
        let saved_s = saved.to_string_lossy().into_owned();
        ok(send(&app, w("torrents/createCategory", &format!("category=films&savePath={}", urlencode(&saved_s)))).await);
        ok(send(&app, w("torrents/editCategory", &format!("category=films&savePath={}", urlencode(&saved_s)))).await);
        assert!(send(&app, q("torrents/categories")).await.1["films"].is_object());
        ok(send(&app, w("torrents/setCategory", &format!("hashes={hash}&category=films"))).await);
        assert_eq!(send(&app, q("torrents/info")).await.1[0]["category"], "films");
        ok(send(&app, w("torrents/createTags", "tags=one,two")).await);
        ok(send(&app, w("torrents/addTags", &format!("hashes={hash}&tags=one,two"))).await);
        assert!(send(&app, q("torrents/info")).await.1[0]["tags"].as_str().unwrap().contains("one"));
        ok(send(&app, w("torrents/removeTags", &format!("hashes={hash}&tags=two"))).await);
        assert!(!send(&app, q("torrents/info")).await.1[0]["tags"].as_str().unwrap().contains("two"));
        ok(send(&app, w("torrents/deleteTags", "tags=one,two")).await);
        assert_eq!(send(&app, q("torrents/tags")).await.1, json!([]));

        // Per-torrent actions.
        let all = format!("hashes={hash}");
        for action in ["stop", "start", "pause", "resume", "reannounce", "topPrio", "bottomPrio", "increasePrio", "decreasePrio"] {
            ok(send(&app, w(&format!("torrents/{action}"), &all)).await);
        }
        ok(send(&app, w("torrents/setForceStart", &format!("{all}&value=true"))).await);
        ok(send(&app, w("torrents/setShareLimits", &format!("{all}&ratioLimit=2&seedingTimeLimit=-2"))).await);
        ok(send(&app, w("torrents/filePrio", &format!("hash={hash}&id=0|1&priority=7"))).await);
        let (status, _) = send(&app, w("torrents/filePrio", &format!("hash={hash}&id=0&priority=3"))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "3 is not a qBittorrent priority");
        let tracker = "http://127.0.0.1:9/announce";
        ok(readd(&app, &session, &hash, w("torrents/addTrackers", &format!("hash={hash}&urls={}", urlencode(tracker)))).await);
        let (_, trackers) = send(&app, one("trackers")).await;
        assert!(trackers.to_string().contains(tracker), "{trackers}");
        let edit = format!("hash={hash}&url={}&newUrl={}", urlencode(tracker), urlencode("http://127.0.0.1:9/b"));
        ok(readd(&app, &session, &hash, w("torrents/editTracker", &edit)).await);
        ok(readd(&app, &session, &hash, w("torrents/removeTrackers", &format!("hash={hash}&urls={}", urlencode("http://127.0.0.1:9/b")))).await);
        assert!(!send(&app, one("trackers")).await.1.to_string().contains("127.0.0.1:9"));
        ok(send(&app, w("torrents/rename", &format!("hash={hash}&name=renamed"))).await);
        ok(send(&app, w("torrents/renameFolder", &format!("hash={hash}&oldPath=set&newPath=set2"))).await);
        assert!(live.data().join("set2/a.bin").exists());
        let wrong = w("torrents/renameFolder", &format!("hash={hash}&oldPath=set2/sub&newPath=x"));
        assert_eq!(send(&app, wrong).await.0, StatusCode::CONFLICT, "only the top folder");
        let to = live.root.join("moved");
        std::fs::create_dir_all(&to).unwrap();
        ok(readd(&app, &session, &hash, w("torrents/setLocation", &format!("{all}&location={}", urlencode(&to.to_string_lossy())))).await);
        assert_eq!(send(&app, w("torrents/setLocation", &format!("{all}&location=relative"))).await.0, StatusCode::BAD_REQUEST);
        ok(readd(&app, &session, &hash, w("torrents/recheck", &all)).await);

        // Add, the way clients upload: multipart, a file part and fields.
        let boundary = "XnanotorrentX";
        let mut body = Vec::new();
        for (name, value) in [("savepath", saved_s.as_str()), ("category", "music"), ("stopped", "true")] {
            body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").bytes());
        }
        body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"torrents\"; filename=\"o.torrent\"\r\nContent-Type: application/x-bittorrent\r\n\r\n").bytes());
        body.extend(&other_bytes);
        body.extend(format!("\r\n--{boundary}--\r\n").bytes());
        let add = cookie(TestRequest::post().uri("/api/v2/torrents/add"))
            .insert_header(("Content-Type", format!("multipart/form-data; boundary={boundary}")))
            .set_payload(body);
        assert_eq!(send(&app, add).await.1, "Ok.");
        let s = session.clone();
        web::block(move || eventually("the upload", || s.torrents(&Default::default()).len() == 2)).await.unwrap();
        // The category is recorded as the engine finishes the add, which can
        // be a moment after the torrent is listed.
        let mut info = Value::Null;
        for _ in 0..100 {
            info = send(&app, q("torrents/info?category=music")).await.1;
            if info.as_array().is_some_and(|a| a.len() == 1) {
                break;
            }
            actix_web::rt::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(info.as_array().unwrap().len(), 1, "a new category on the fly, and the filter: {info}");
        let second = info[0]["hash"].as_str().unwrap().to_owned();
        assert_eq!(send(&app, w("torrents/add", "urls=https://example.com/x.torrent")).await.1, "Fails.", "only magnets from urls");
        assert_eq!(send(&app, w("torrents/add", "urls=magnet:?xt=x&savepath=relative")).await.0, StatusCode::BAD_REQUEST);

        // Remove, with and without the files.
        ok(send(&app, w("torrents/delete", &format!("hashes={second}&deleteFiles=true"))).await);
        ok(send(&app, w("torrents/removeCategories", "categories=films\nmusic")).await);
        assert_eq!(send(&app, q("torrents/categories")).await.1, json!({}));
        ok(send(&app, w("torrents/delete", &format!("{all}&deleteFiles=false"))).await);
        let s = session.clone();
        web::block(move || eventually("both removals", || s.torrents(&Default::default()).is_empty())).await.unwrap();

        // Logging out ends the cookie.
        ok(send(&app, w("auth/logout", "")).await);
        assert_eq!(send(&app, q("app/version")).await.0, StatusCode::FORBIDDEN);
    });
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// A plugin that draws every surface the browser can reach, and says in its
/// status line what reached it.
const DESK: &str = r#"-- permissions: ui, search
-- version: 1.0
ui_window("Desk")
ui_icon("M 0 0 L 16 16 Z")
ui_configurable(true)
ui_input("Type here")
ui_buttons({ { id = "go", label = "Go" } })
ui_details_tab("Desk facts")
ui_column("Desk col")
ui_file_menu({ { id = "f", label = "File thing" } })
ui_torrent_menu({ { id = "t", label = "Torrent thing" } })
search_engine("Desk search", { "movies", "nonsense" })
function on_ui_button(id, input) ui_status("button " .. id .. " " .. input) end
function on_ui_menu(id) ui_status("menu " .. id) ui_show() end
function on_ui_open() ui_form("settings", "Settings", { { id = "k", label = "K" } }) end
function on_ui_form(id, values) ui_status("form " .. id .. " " .. values.k) ui_form_close() end
function on_ui_form_cancel(id) ui_status("cancel " .. id) end
function on_torrent_menu(id, hashes) ui_status("torrents " .. id .. " " .. #hashes) end
function on_file_menu(id, hash, index, name) ui_status("file " .. id .. " " .. index) end
function on_details(hash)
    ui_column_values({ [hash] = "seen" })
    ui_details(hash, { { label = "Seen", value = hash } })
end
function on_search(query, category)
    search_results({ { name = "Desk " .. query .. " " .. category, link = "magnet:?xt=urn:btih:DESK",
                       size = "1 GiB", seeds = 3, leechers = 1 } })
end
function on_search_download(link) ui_status("download " .. link) end
function on_ui_row(id) error("no row " .. id) end
function on_ui_configure()
    ui_details_tab("")
    ui_column("")
end
"#;

/// A search engine with no download handler of its own, in the other
/// language: what it finds is added like any link.
const PLAIN: &str = r#"//! permissions: search
search_engine("Plain", ["movies"]);
fn on_search(query, category) {
    search_results([#{ name: "Plain " + query, link: PLAIN_MAGNET, size: 5, seeds: 1, leechers: 0 }]);
}
"#;

const PLAIN_MAGNET: &str = "magnet:?xt=urn:btih:abcdef0123456789abcdef0123456789abcdef01&dn=Plain";

/// No window at all - only an item on the file menu, and a column.
const MENU_ONLY: &str = r#"-- permissions: ui
ui_file_menu({ { id = "play", label = "Play" } })
function on_file_menu(id, hash, index, name)
    ui_column("M")
    ui_column_values({ [hash] = "m" })
    ui_status_bar("menuonly " .. id .. " " .. name)
end
"#;

/// Poll a GET until `done` holds of its answer.
async fn poll<S>(app: &S, uri: &str, done: impl Fn(&(StatusCode, Value)) -> bool) -> (StatusCode, Value)
where
    S: Service<actix_http::Request, Response = ServiceResponse, Error = actix_web::Error>,
{
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let reply = send(app, get(uri)).await;
        if done(&reply) {
            return reply;
        }
        assert!(Instant::now() < until, "timed out polling {uri}; last {reply:?}");
        // The host runs on its own thread; nothing on this runtime is waiting.
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The plugin and search routes against a real plugin host over a real
/// session: what a plugin draws is what the browser reads, a click from the
/// browser reaches the plugin's handler (but cannot fill in a form that is not
/// open, and cannot open a window on the desktop), searches run through every
/// engine, a result goes to the engine that found it, switching a plugin off
/// from the browser takes it away, an upload is held for the desktop, and an
/// update is only ever fetched over https.
#[test]
fn the_plugin_routes_drive_a_real_plugin_host() {
    use crate::plugins::{self, testing::Host};

    let live = Live::start("webplugins");
    let hash = live.seed(&folder(&live.data().join("set")), TorrentVersion::V1);
    let session = live.session.clone().unwrap();
    let st = state(&live);
    let dir = plugins::plugin_dir(&st.env);
    std::fs::create_dir_all(&dir).unwrap();
    let plain = PLAIN.replace("PLAIN_MAGNET", &format!("{PLAIN_MAGNET:?}"));
    for (file, source) in [
        ("desk.lua", DESK),
        ("plain.rhai", plain.as_str()),
        ("menuonly.lua", MENU_ONLY),
        ("old.lua", "-- version: 1\n-- update: http://127.0.0.1:9/old.lua\nfunction on_tick() end"),
        ("tls.lua", "-- version: 1\n-- update: https://127.0.0.1:9/tls.lua\nfunction on_tick() end"),
    ] {
        std::fs::write(dir.join(file), source).unwrap();
        plugins::grant(&st.cfg, file.split('.').next().unwrap(), &plugins::declared(source).0);
    }
    let host = Host::start(session.clone(), st.cfg.clone(), st.env.clone());
    let opened = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    {
        let opened = opened.clone();
        plugins::ui::set_presenter(|| {}, move |name| opened.lock().unwrap().push(name));
    }

    actix_web::rt::System::new().block_on(async {
        let app = app(st.clone(), false).await;
        let event = |plugin: &str, body: Value| post(&format!("/api/plugins/{plugin}/event"), body);
        let status = |want: &'static str| move |r: &(StatusCode, Value)| r.1["status"] == want;

        // What it drew, as the browser reads it - once every top level has
        // run, which the last plugin loaded registering its engine shows.
        poll(&app, "/api/search/engines", |r| r.1.as_array().is_some_and(|e| e.len() == 2)).await;
        let (_, desk) = send(&app, get("/api/plugins/desk")).await;
        assert_eq!(desk["title"], "Desk");
        assert_eq!(desk["placeholder"], "Type here");
        assert_eq!(desk["buttons"], json!([["go", "Go"]]));
        assert_eq!(desk["configurable"], true);
        let (_, list) = send(&app, get("/api/plugins")).await;
        let row = |name: &str| list.as_array().unwrap().iter().find(|p| p["name"] == name).cloned().unwrap();
        let d = row("desk");
        assert_eq!((&d["has_window"], &d["title"], &d["icon"]), (&json!(true), &json!("Desk"), &json!("M 0 0 L 16 16 Z")));
        assert_eq!((&d["enabled"], &d["needs_approval"], &d["error"]), (&json!(true), &json!(false), &Value::Null));
        assert_eq!(d["permissions"], json!(["ui", "search"]));
        assert_eq!(d["version"], "1.0");
        assert_eq!(row("menuonly")["has_window"], false);
        assert_eq!(send(&app, get("/api/plugins/menuonly")).await.0, StatusCode::NOT_FOUND, "it has no window");

        // Clicks.
        let click = event("desk", json!({ "kind": "button", "id": "go", "input": "hello" }));
        assert_eq!(send(&app, click).await.0, StatusCode::ACCEPTED);
        poll(&app, "/api/plugins/desk", status("button go hello")).await;
        assert_eq!(send(&app, event("desk", json!({ "kind": "menu", "id": "m" }))).await.0, StatusCode::ACCEPTED);
        poll(&app, "/api/plugins/desk", status("menu m")).await;
        assert!(opened.lock().unwrap().is_empty(), "a browser's click put a window on the desktop");

        // A form only once it is open - the values sent before it was are
        // dropped, which the status still saying "menu m" shows: events
        // are handled in order.
        let fill = |value: &str| event("desk", json!({ "kind": "form", "id": "settings", "values": [["k", value]] }));
        assert_eq!(send(&app, fill("sneaky")).await.0, StatusCode::ACCEPTED);
        send(&app, event("desk", json!({ "kind": "opened" }))).await;
        let (_, form) = poll(&app, "/api/plugins/desk", |r| r.1["form_id"] == "settings").await;
        assert_eq!(form["status"], "menu m");
        assert_eq!(form["fields"][0]["id"], "k");
        send(&app, fill("v")).await;
        let (_, closed) = poll(&app, "/api/plugins/desk", status("form settings v")).await;
        assert_eq!(closed["form_id"], "", "the plugin closed its form");
        send(&app, event("desk", json!({ "kind": "opened" }))).await;
        poll(&app, "/api/plugins/desk", |r| r.1["form_id"] == "settings").await;
        send(&app, event("desk", json!({ "kind": "formcancel", "id": "settings" }))).await;
        poll(&app, "/api/plugins/desk", status("cancel settings")).await;

        // The context menus, one of them from a plugin with no window.
        send(&app, event("desk", json!({ "kind": "torrentmenu", "id": "t", "hashes": [hash] }))).await;
        poll(&app, "/api/plugins/desk", status("torrents t 1")).await;
        send(&app, event("desk", json!({ "kind": "filemenu", "id": "f", "hash": hash, "index": 2, "name": "a.bin" }))).await;
        poll(&app, "/api/plugins/desk", status("file f 2")).await;
        let (_, items) = send(&app, get("/api/plugins/file-menu")).await;
        let items: Vec<(&str, &str)> = items.as_array().unwrap().iter().map(|i| (i["plugin"].as_str().unwrap(), i["id"].as_str().unwrap())).collect();
        assert_eq!(items, [("desk", "f"), ("menuonly", "play")], "in plugin order");
        let play = event("menuonly", json!({ "kind": "filemenu", "id": "play", "hash": hash, "index": 0, "name": "a.bin" }));
        assert_eq!(send(&app, play).await.0, StatusCode::ACCEPTED, "a file-menu item reaches a plugin with no window");
        poll(&app, "/api/session", |r| r.1["plugins"]["status"] == "menuonly play a.bin").await;

        // The details tab: asked once, then read back as the plugin answers.
        let details = format!("/api/plugins/details/{hash}");
        let (status_code, asked) = send(&app, get(&format!("{details}?ask=1"))).await;
        assert_eq!(status_code, StatusCode::OK);
        assert_eq!(asked[0]["title"], "Desk facts");
        poll(&app, &details, |r| r.1[0]["rows"] == json!([["Seen", hash]])).await;
        let (_, other) = send(&app, get("/api/plugins/details/0000")).await;
        assert_eq!(other[0]["rows"], json!([]), "the answer was about another torrent");

        // The main window's share: two plugins' columns are one, unnamed.
        let (_, info) = send(&app, get("/api/session")).await;
        let main = &info["plugins"];
        assert_eq!(main["column"], json!({ "title": null, "values": { hash.as_str(): "seen \u{b7} m" } }));
        assert_eq!((&main["details"], &main["search"]), (&json!(true), &json!(true)));
        assert_eq!(main["torrent_menu"][0]["label"], "Torrent thing");

        // A handler that fails says so where someone is looking.
        send(&app, event("desk", json!({ "kind": "row", "id": "r1" }))).await;
        let (_, failed) = poll(&app, "/api/plugins/desk", |r| r.1["status"].as_str().is_some_and(|s| s.starts_with("on_ui_row failed:"))).await;
        assert!(failed["status"].as_str().unwrap().contains("no row r1"), "{failed}");
        // Configure: this one takes its details tab and its column down,
        // which leaves one column, under its own plugin's caption.
        send(&app, event("desk", json!({ "kind": "configure" }))).await;
        let (_, info) = poll(&app, "/api/session", |r| r.1["plugins"]["details"] == false).await;
        assert_eq!(info["plugins"]["column"], json!({ "title": "M", "values": { hash.as_str(): "m" } }));

        // Search: every engine that searches the category, in turn.
        let (_, engines) = send(&app, get("/api/search/engines")).await;
        assert_eq!(
            engines,
            json!([
                { "id": "desk", "plugin": "desk", "name": "", "title": "Desk search", "categories": ["all", "movies"] },
                { "id": "plain", "plugin": "plain", "name": "", "title": "Plain", "categories": ["all", "movies"] },
            ])
        );
        let start = |body: Value| post("/api/search", body);
        let (code, started) = send(&app, start(json!({ "query": " ubuntu ", "category": "movies" }))).await;
        assert_eq!(code, StatusCode::OK);
        let id = started["id"].as_u64().unwrap();
        let (_, done) = poll(&app, &format!("/api/search/{id}"), |r| r.1["running"] == false).await;
        assert_eq!(done["query"], "ubuntu");
        let hits = done["results"].as_array().unwrap();
        assert_eq!(hits.len(), 2, "{done}");
        assert_eq!(hits[0]["name"], "Desk ubuntu movies");
        assert_eq!((&hits[0]["engine"], &hits[0]["engine_title"]), (&json!("desk"), &json!("Desk search")));
        assert_eq!((&hits[0]["size"], &hits[0]["seeds"], &hits[0]["leechers"]), (&json!(1_073_741_824), &json!(3), &json!(1)));
        assert_eq!((&hits[1]["name"], &hits[1]["engine_title"]), (&json!("Plain ubuntu"), &json!("Plain")));

        let (_, one) = send(&app, start(json!({ "query": "x", "engine": "plain" }))).await;
        let (_, one) = poll(&app, &format!("/api/search/{}", one["id"]), |r| r.1["running"] == false).await;
        assert_eq!(one["results"].as_array().unwrap().len(), 1, "only the engine asked for");
        assert_eq!(one["category"], "all");
        assert_eq!(send(&app, start(json!({ "query": "x", "category": "music" }))).await.0, StatusCode::NOT_FOUND, "nobody searches music");
        assert_eq!(send(&app, start(json!({ "query": "  " }))).await.0, StatusCode::NOT_FOUND, "nothing to search for");
        let (_, bogus) = send(&app, start(json!({ "query": "x", "category": "bogus" }))).await;
        let bogus = bogus["id"].as_u64().unwrap();
        assert_eq!(send(&app, post(&format!("/api/search/{bogus}/stop"), json!({}))).await.0, StatusCode::NO_CONTENT);
        let (_, stopped) = send(&app, get(&format!("/api/search/{bogus}"))).await;
        assert_eq!((&stopped["category"], &stopped["stopped"], &stopped["running"]), (&json!("all"), &json!(true), &json!(false)));

        // A result goes back to the engine that found it, or is added as a
        // link when that engine has nothing to say about fetching it.
        let pick = |engine: &str, link: &str| post("/api/search/download", json!({ "engine": engine, "link": link }));
        assert_eq!(send(&app, pick("desk", "magnet:?xt=urn:btih:DESK")).await.0, StatusCode::ACCEPTED);
        poll(&app, "/api/plugins/desk", status("download magnet:?xt=urn:btih:DESK")).await;
        assert_eq!(send(&app, pick("plain", PLAIN_MAGNET)).await.0, StatusCode::ACCEPTED);
        let s = session.clone();
        web::block(move || eventually("the picked magnet", || s.exists("abcdef0123456789abcdef0123456789abcdef01"))).await.unwrap();
        assert_eq!(send(&app, pick("plain", " ")).await.0, StatusCode::NOT_FOUND, "no link, nothing to add");

        // Switched off from the browser, and back on.
        let switch = |name: &str, on: bool| post(&format!("/api/plugins/{name}/enabled"), json!({ "enabled": on }));
        assert_eq!(send(&app, switch("desk", false)).await.0, StatusCode::NO_CONTENT);
        poll(&app, "/api/plugins/desk", |r| r.0 == StatusCode::NOT_FOUND).await;
        poll(&app, "/api/search/engines", |r| r.1.as_array().is_some_and(|e| e.len() == 1)).await;
        let (_, list) = send(&app, get("/api/plugins")).await;
        assert!(list.as_array().unwrap().iter().any(|p| p["name"] == "desk" && p["enabled"] == false), "{list}");
        assert_eq!(send(&app, switch("nope", false)).await.0, StatusCode::NOT_FOUND);
        assert_eq!(plugins::disabled(&st.cfg), ["desk".to_owned()].into(), "only a plugin that is there is written down");
        assert_eq!(send(&app, switch("desk", true)).await.0, StatusCode::NO_CONTENT);
        poll(&app, "/api/plugins/desk", |r| r.0 == StatusCode::OK).await;

        // An upload goes in, and waits for the desktop - even asking for
        // nothing.
        let upload = |name: &str, code: &str| post("/api/plugins/install", json!({ "file_name": name, "content": b64(code.as_bytes()) }));
        let (code, installed) = send(&app, upload("webby.lua", "-- permissions: ui\nui_window('Webby')")).await;
        assert_eq!((code, &installed["name"]), (StatusCode::OK, &json!("webby")));
        let (code, _) = send(&app, upload("quiet.lua", "function on_tick() end")).await;
        assert_eq!(code, StatusCode::OK);
        let (_, list) = send(&app, get("/api/plugins")).await;
        let row = |name: &str| list.as_array().unwrap().iter().find(|p| p["name"] == name).cloned().unwrap();
        assert_eq!((&row("webby")["needs_approval"], &row("webby")["permissions"]), (&json!(true), &json!(["ui"])));
        assert_eq!((&row("quiet")["needs_approval"], &row("quiet")["permissions"]), (&json!(true), &json!([])));
        assert!(dir.join("webby.lua").is_file());
        let (code, again) = send(&app, upload("webby.lua", "function on_tick() end")).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "never over a plugin that is there: {again}");
        let (code, _) = send(&app, post("/api/plugins/install", json!({ "file_name": "x.lua", "content": "not base64!" }))).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        let (code, plain_http) = send(&app, post("/api/plugins/install", json!({ "url": "http://127.0.0.1:9/x.lua" }))).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(plain_http.to_string().contains("https"), "{plain_http}");
        plugins::grant(&st.cfg, "webby", &plugins::declared("-- permissions: ui").0);
        host.reload();
        poll(&app, "/api/plugins/webby", |r| r.0 == StatusCode::OK).await;

        // Updates: fetched over https only, and a failure is reported per
        // plugin rather than failing the request.
        let (code, updates) = send(&app, post("/api/plugins/update", json!({}))).await;
        assert_eq!(code, StatusCode::OK);
        let updates = updates.as_array().unwrap();
        assert_eq!(updates.len(), 2, "{updates:?}");
        assert_eq!(updates[0]["name"], "old");
        assert_eq!(updates[0]["error"], "plugins are only fetched over https://");
        assert_eq!((&updates[1]["name"], &updates[1]["from"], &updates[1]["to"]), (&json!("tls"), &json!("1"), &json!("")));
        assert!(updates[1]["error"].is_string(), "nothing is listening there: {updates:?}");

        // A proxy that cannot be used is never a reason to go direct: a
        // picked result that would need fetching is dropped instead. The
        // pick after it reaching its plugin shows the first was handled.
        st.cfg.set("libtorrent.proxy_type", &2_i64);
        st.cfg.set("libtorrent.proxy_host", &"not a host name");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let link = format!("http://{}/x.torrent", listener.local_addr().unwrap());
        assert_eq!(send(&app, pick("plain", &link)).await.0, StatusCode::ACCEPTED);
        send(&app, pick("desk", "magnet:?xt=urn:btih:LAST")).await;
        poll(&app, "/api/plugins/desk", status("download magnet:?xt=urn:btih:LAST")).await;
        assert!(listener.accept().is_err(), "fetched past an unusable proxy");
    });
    drop(host);
}
