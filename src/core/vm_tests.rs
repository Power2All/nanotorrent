//! What the ordinary tests only record or fake, done for real: a notification
//! put on the desktop, `.torrent` and `magnet:` registered with Windows, and
//! plugins and the update check fetched over https from a server whose
//! certificate authority the operating system trusts.
//!
//! For a throwaway VM, never a desktop anyone works at: each test is ignored,
//! and also does nothing unless `NT_REAL_DESKTOP=1` is set, so `--ignored` on
//! its own still changes nothing. `docs/BUILDING.md` ("In a VM") has the
//! steps, including the CA these tests expect the VM to trust.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn real() -> bool {
    let real = std::env::var_os("NT_REAL_DESKTOP").is_some();
    if !real {
        eprintln!("skipped: for a throwaway VM only, with NT_REAL_DESKTOP=1 - see docs/BUILDING.md");
    }
    real
}

fn cfg() -> crate::core::configuration::Configuration {
    let db = Arc::new(crate::core::database::Database::open_in_memory().unwrap());
    db.migrate().unwrap();
    crate::core::configuration::Configuration::new(db)
}

/// A finished download's notification, shown the way the program shows it.
/// Prints `NT-NOTIFIED <text>` so whoever runs it can look for it on screen
/// (or, on Linux, in `dbus-monitor`). On Windows it is also looked up in the
/// notification database, which is where a toast Windows accepted ends up.
#[test]
#[ignore = "shows a real notification; for a VM - see docs/BUILDING.md"]
fn a_finished_download_shows_a_real_notification() {
    if !real() {
        return;
    }
    super::REAL_DESKTOP.store(true, Ordering::SeqCst);
    let text = format!("VM check {}", std::process::id());
    crate::core::toast::register();
    crate::core::toast::download_complete("Download complete", &text);
    println!("NT-NOTIFIED {text}");

    #[cfg(windows)]
    {
        let local = std::env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA");
        let db = std::path::Path::new(&local).join(r"Microsoft\Windows\Notifications\wpndatabase.db");
        let start = Instant::now();
        loop {
            // Read through a copy: the notification service holds the file.
            let copy = std::env::temp_dir().join(format!("nt-wpn-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&copy);
            for suffix in ["", "-wal", "-shm"] {
                let from = db.with_file_name(format!("wpndatabase.db{suffix}"));
                let _ = std::fs::copy(&from, copy.join(format!("wpndatabase.db{suffix}")));
            }
            let found = rusqlite::Connection::open(copy.join("wpndatabase.db"))
                .and_then(|c| {
                    c.query_row(
                        "SELECT count(*) FROM Notification WHERE instr(CAST(Payload AS TEXT), ?1) > 0",
                        [&text],
                        |row| row.get::<_, i64>(0),
                    )
                })
                .unwrap_or(0);
            let _ = std::fs::remove_dir_all(&copy);
            if found > 0 {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(15), "Windows has no toast saying {text:?}");
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

/// Preferences ▸ Associate: `.torrent` files and `magnet:` links go to this
/// program. Registered for the test binary itself, so the runner checks what
/// Windows resolves them to (`AssocQueryString`, which honours the user's own
/// choice the way Explorer does) and removes the keys after.
#[cfg(windows)]
#[test]
#[ignore = "registers file associations; for a VM - see docs/BUILDING.md"]
fn torrent_files_and_magnet_links_are_registered_with_windows() {
    if !real() {
        return;
    }
    crate::core::file_assoc::register_torrent().unwrap();
    println!("NT-ASSOCIATED {}", std::env::current_exe().unwrap().display());
}

/// A tiny HTTPS server on loopback, with the certificate and key in `tls`,
/// answering the routes `routes` makes from its own base URL and 404 to
/// anything else. Returns that base, `https://localhost:<port>`.
fn serve_https(tls: &std::path::Path, routes: impl FnOnce(&str) -> Vec<(String, Vec<u8>)>) -> String {
    use std::io::{Read, Write};
    let config = crate::webui::tls::build(
        &std::fs::read(tls.join("server.pem")).unwrap(),
        &std::fs::read(tls.join("server.key")).unwrap(),
    )
    .unwrap();
    let config = Arc::new(config);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("https://localhost:{}", listener.local_addr().unwrap().port());
    let routes = routes(&base);
    std::thread::spawn(move || {
        for tcp in listener.incoming().flatten() {
            let Ok(conn) = rustls::ServerConnection::new(config.clone()) else { continue };
            let mut stream = rustls::StreamOwned::new(conn, tcp);
            let mut request = Vec::new();
            let mut buf = [0_u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let line = String::from_utf8_lossy(&request);
            let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
            let (status, body) = match routes.iter().find(|(p, _)| *p == path) {
                Some((_, body)) => ("200 OK", body.clone()),
                None => ("404 Not Found", Vec::new()),
            };
            let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
            stream.conn.send_close_notify();
            let _ = stream.flush();
        }
    });
    base
}

/// Over real https, with the operating system deciding the certificate is
/// good: a plugin installs from a URL with its translations, updates itself
/// to the newer copy its `update:` line names, and the update check reads a
/// release. A server whose certificate the system does not trust is refused,
/// so the first part is the trust store at work and not a check left off.
///
/// `NT_TLS_DIR` holds `server.pem`/`server.key` for `localhost`, signed by a
/// CA the VM trusts, and `untrusted.pem`/`untrusted.key`, self-signed.
#[test]
#[ignore = "needs a CA the system trusts; for a VM - see docs/BUILDING.md"]
fn plugins_and_the_update_check_fetch_over_real_https() {
    if !real() {
        return;
    }
    let tls = std::path::PathBuf::from(std::env::var_os("NT_TLS_DIR").expect("NT_TLS_DIR"));
    crate::webui::tls::ensure_crypto_provider();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let cfg = cfg();

    let v2 = b"-- permissions: read\n-- version: 2.0\nfunction on_tick() end\n".to_vec();
    let base = serve_https(&tls, |base| {
        vec![
            (
                "/p/vmcheck.lua".to_owned(),
                format!("-- permissions: read\n-- version: 1.0\n-- update: {base}/p/v2/vmcheck.lua\nfunction on_tick() end\n")
                    .into_bytes(),
            ),
            ("/p/vmcheck_translations.json".to_owned(), br#"{"en-US":{"hello":"Hello"}}"#.to_vec()),
            ("/p/v2/vmcheck.lua".to_owned(), v2.clone()),
            (
                "/releases/latest".to_owned(),
                br#"{"tag_name":"v99.0.0","html_url":"https://example.invalid/releases/v99.0.0"}"#.to_vec(),
            ),
        ]
    });

    let dir = crate::bittorrent::scratch_dir("vm-https");
    let fetch = crate::plugins::install::fetcher(rt.handle().clone(), &cfg).unwrap();
    let name = crate::plugins::install::install_url(&cfg, &fetch, &dir, &format!("{base}/p/vmcheck.lua"), false)
        .expect("installing over trusted https");
    assert_eq!(name, "vmcheck");
    assert!(dir.join("vmcheck.lua").exists());
    assert!(dir.join("vmcheck_translations.json").exists(), "the translations were not fetched");

    let updates = crate::plugins::install::update_all(&fetch, &dir);
    assert_eq!(updates.len(), 1, "{updates:?}");
    assert_eq!((updates[0].to.as_str(), updates[0].error.as_deref()), ("2.0", None));
    assert!(std::fs::read_to_string(dir.join("vmcheck.lua")).unwrap().contains("version: 2.0"));

    let slot: crate::updatechecker::Slot = Arc::new(Mutex::new(None));
    let url: &'static str = Box::leak(format!("{base}/releases/latest").into_boxed_str());
    crate::updatechecker::check_at(url, rt.handle(), &cfg, slot.clone(), true);
    let start = Instant::now();
    let report = loop {
        if let Some(report) = slot.lock().unwrap().take() {
            break report;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "the update check never reported");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(report.error, None);
    assert_eq!(report.update.map(|u| u.version).as_deref(), Some("99.0.0"));

    // The same, from a server the system has no reason to trust.
    let stranger = tls.join("untrusted");
    let _ = std::fs::create_dir_all(&stranger);
    std::fs::copy(tls.join("untrusted.pem"), stranger.join("server.pem")).unwrap();
    std::fs::copy(tls.join("untrusted.key"), stranger.join("server.key")).unwrap();
    let bad = serve_https(&stranger, |_| vec![("/p/evil.lua".to_owned(), v2)]);
    let err = crate::plugins::install::install_url(&cfg, &fetch, &dir, &format!("{bad}/p/evil.lua"), false)
        .expect_err("an untrusted certificate was accepted");
    println!("refused as it should be: {err}");
    assert!(err.to_lowercase().contains("certificate"), "the reason is not said: {err}");
    assert!(!dir.join("evil.lua").exists());
    let _ = std::fs::remove_dir_all(dir);
}
