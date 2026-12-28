// Port of src/picotorrent/core/geoip.cpp - resolves peer IP addresses to
// countries with a MaxMind GeoLite2 database. The (gzipped) database is
// downloaded from the `geoip.database_url` setting, cached in the data
// folder and refreshed weekly, like the original.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::core::configuration::Configuration;
use crate::core::environment::Environment;

const REFRESH_AFTER: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub struct GeoIp {
    reader: Mutex<Option<maxminddb::Reader<Vec<u8>>>>,
}

impl GeoIp {
    /// Start with no database and fetch one in the background.
    ///
    /// Returns immediately: peer rows show no country until it arrives, which
    /// is better than delaying startup on a network request.
    pub fn new() -> Arc<GeoIp> {
        Arc::new(GeoIp {
            reader: Mutex::new(None),
        })
    }

    /// Load the database in the background (cache first, then download).
    pub fn spawn_load(
        self: &Arc<Self>,
        handle: &tokio::runtime::Handle,
        env: &Environment,
        cfg: &Configuration,
    ) {
        if !cfg.get_bool("geoip.enabled") {
            return;
        }
        let Some(url) = cfg.get_string("geoip.database_url").filter(|u| !u.is_empty()) else {
            return;
        };

        let cache = env.get_application_data_path().join("geoip.mmdb");
        let this = self.clone();
        // Built here because `cfg` is a borrow and the task is 'static. Through
        // the proxy when one is set, like every other request this app makes.
        let client = crate::core::http::client(cfg);

        handle.spawn(async move {
            match load_database(client, &url, &cache).await {
                Ok(data) => match maxminddb::Reader::from_source(data) {
                    Ok(reader) => {
                        tracing::info!("GeoIP database loaded");
                        *this.reader.lock().unwrap() = Some(reader);
                    }
                    Err(err) => tracing::warn!("failed to parse GeoIP database: {err}"),
                },
                Err(err) => tracing::warn!("failed to load GeoIP database: {err:#}"),
            }
        });
    }

    /// ISO 3166-1 alpha-2 code and display name, for the flag icon plus its
    /// label. The code is what the flag table is keyed by; either half can be
    /// missing from the database, so both are optional.
    pub fn lookup(&self, addr: &str) -> Option<(Option<String>, String)> {
        let ip = addr.parse::<SocketAddr>().ok()?.ip();
        let reader = self.reader.lock().ok()?;
        let lookup = reader.as_ref()?.lookup(ip).ok()?;
        let country = lookup.decode::<maxminddb::geoip2::Country>().ok()??;
        let country = country.country;
        let iso = country.iso_code.map(str::to_string);
        let name = country
            .names
            .english
            .map(str::to_string)
            .or_else(|| iso.clone())?;
        Some((iso, name))
    }
}

/// The country database, from the on-disk cache when it is fresh enough and
/// from the network otherwise.
///
/// A `client` that could not be built - a proxy that is configured but
/// unusable - is a failed download, not a reason to go direct: the stale cache
/// is still used, and nothing leaves this machine around the proxy.
async fn load_database(
    client: reqwest::Result<reqwest::Client>,
    url: &str,
    cache: &PathBuf,
) -> anyhow::Result<Vec<u8>> {
    // Fresh enough cache?
    if let Ok(meta) = tokio::fs::metadata(cache).await
        && meta
            .modified()
            .ok()
            .and_then(|m| m.elapsed().ok())
            .is_some_and(|age| age < REFRESH_AFTER)
        && let Ok(data) = tokio::fs::read(cache).await
    {
        return Ok(data);
    }

    let fresh = match client {
        Ok(client) => download(&client, url).await,
        Err(err) => Err(err.into()),
    };
    match fresh {
        Ok(data) => {
            let _ = tokio::fs::write(cache, &data).await;
            Ok(data)
        }
        // Download failed - fall back to a stale cache if one exists.
        Err(err) => match tokio::fs::read(cache).await {
            Ok(data) => {
                tracing::warn!("GeoIP download failed ({err:#}), using cached database");
                Ok(data)
            }
            Err(_) => Err(err),
        },
    }
}

/// Fetch and decompress the database. DB-IP ships it gzipped.
async fn download(client: &reqwest::Client, url: &str) -> anyhow::Result<Vec<u8>> {
    // Month-stamped URLs (DB-IP publishes one file per month). If the
    // current month isn't up yet, fall back to the previous one.
    if url.contains("{YYYY-MM}") {
        let now = chrono::Utc::now();
        let this_month = url.replace("{YYYY-MM}", &now.format("%Y-%m").to_string());
        match download_raw(client, &this_month).await {
            Ok(data) => return Ok(data),
            Err(err) => tracing::debug!("GeoIP download {this_month} failed: {err:#}"),
        }
        let previous = now - chrono::Duration::days(28);
        let last_month = url.replace("{YYYY-MM}", &previous.format("%Y-%m").to_string());
        return download_raw(client, &last_month).await;
    }

    download_raw(client, url).await
}

/// One HTTP GET, with no decompression - split out so [`download`] can decide
/// what to do with the bytes.
async fn download_raw(client: &reqwest::Client, url: &str) -> anyhow::Result<Vec<u8>> {
    use std::io::Read;

    let response = client.get(url).send().await?.error_for_status()?;
    let bytes = response.bytes().await?;

    // The database ships gzipped (…mmdb.gz); accept plain files too.
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(&bytes[..]).read_to_end(&mut out)?;
        Ok(out)
    } else {
        Ok(bytes.to_vec())
    }
}

/// A loopback HTTP server for the tests of code that downloads something -
/// here and the update check - so none of them reaches the internet.
///
/// Answers every request from `routes`, by path, with `(status, body)`; a path
/// it does not know gets a 404. Hands back the base URL and the paths asked
/// for, in order, so a test can see what was - and was not - requested.
#[cfg(test)]
pub(crate) fn serve_http(
    routes: Vec<(&'static str, u16, Vec<u8>)>,
) -> (String, Arc<Mutex<Vec<String>>>) {
    use std::io::{BufRead, BufReader, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let base = format!("http://{}", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = asked.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
            // The headers, up to the blank line; nothing here sends a body.
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                    break;
                }
            }
            let (status, body) = routes
                .iter()
                .find(|(p, _, _)| *p == path)
                .map_or((404, &b"{}"[..]), |(_, s, b)| (*s, &b[..]));
            log.lock().unwrap().push(path);
            let head = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    (base, asked)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A complete MaxMind DB, built by hand: an IPv4 tree of one node, whose
    /// left half (0.0.0.0/1) is the Netherlands and whose right half has no
    /// data. Small enough to read, and real enough for the reader this module
    /// uses - which is the point, since no test data ships with the crate.
    fn mmdb() -> Vec<u8> {
        fn text(s: &str) -> Vec<u8> {
            let mut v = vec![(2 << 5) | s.len() as u8];
            v.extend_from_slice(s.as_bytes());
            v
        }
        let map = |pairs: u8| (7 << 5) | pairs;
        let mut out = Vec::new();
        // The tree: one node of two 24-bit records. node_count (1) + 16 +
        // offset 0 points at the first record of the data section; node_count
        // itself means "nothing here".
        out.extend_from_slice(&[0, 0, 17, 0, 0, 1]);
        out.extend_from_slice(&[0; 16]);
        // The data section: {country: {iso_code: NL, names: {en: Netherlands}}}.
        out.push(map(1));
        out.extend(text("country"));
        out.push(map(2));
        out.extend(text("iso_code"));
        out.extend(text("NL"));
        out.extend(text("names"));
        out.push(map(1));
        out.extend(text("en"));
        out.extend(text("Netherlands"));
        // The metadata, after its marker.
        out.extend_from_slice(b"\xAB\xCD\xEFMaxMind.com");
        out.push(map(9));
        for (key, value) in [
            ("node_count", vec![(6 << 5) | 1, 1]),
            ("record_size", vec![(5 << 5) | 1, 24]),
            ("ip_version", vec![(5 << 5) | 1, 4]),
            ("binary_format_major_version", vec![(5 << 5) | 1, 2]),
            ("binary_format_minor_version", vec![5 << 5]),
            // uint64 is an extended type: 0 in the type bits, then 9 - 7.
            ("build_epoch", vec![1, 2, 1]),
            ("database_type", text("Test-Country")),
            // So is an array: 11 - 7.
            ("languages", [vec![1, 4], text("en")].concat()),
            ("description", [vec![map(1)], text("en"), text("test")].concat()),
        ] {
            out.extend(text(key));
            out.extend(value);
        }
        out
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(bytes).unwrap();
        gz.finish().unwrap()
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    fn cfg(enabled: bool, url: &str) -> Configuration {
        let db = Arc::new(crate::core::database::Database::open_in_memory().unwrap());
        db.migrate().unwrap();
        let cfg = Configuration::new(db);
        cfg.set("geoip.enabled", &enabled);
        cfg.set("geoip.database_url", &url);
        cfg
    }

    fn client() -> reqwest::Result<reqwest::Client> {
        reqwest::Client::builder().build()
    }

    /// Age a file past the weekly refresh.
    fn make_stale(path: &std::path::Path) {
        let old = std::time::SystemTime::now() - REFRESH_AFTER - Duration::from_secs(3600);
        std::fs::File::options().write(true).open(path).unwrap().set_modified(old).unwrap();
    }

    /// The whole path a peer's country takes: downloaded gzipped from the
    /// configured URL, unpacked, cached beside the profile, loaded - and then
    /// an address in it resolves, one outside it does not, and nothing that
    /// is not an address panics.
    #[test]
    fn a_downloaded_database_is_cached_and_resolves_peers() {
        let (base, asked) = serve_http(vec![("/country.mmdb.gz", 200, gzip(&mmdb()))]);
        let dir = crate::bittorrent::scratch_dir("geoip-load");
        let env = Environment::at(dir.clone());
        let rt = runtime();
        let geoip = GeoIp::new();
        assert_eq!(geoip.lookup("1.2.3.4:6881"), None, "a country before any database");

        geoip.spawn_load(rt.handle(), &env, &cfg(true, &format!("{base}/country.mmdb.gz")));
        let start = std::time::Instant::now();
        while geoip.lookup("1.2.3.4:6881").is_none() {
            assert!(start.elapsed() < Duration::from_secs(10), "never loaded; asked {asked:?}");
            std::thread::sleep(Duration::from_millis(20));
        }

        assert_eq!(
            geoip.lookup("1.2.3.4:6881"),
            Some((Some(String::from("NL")), String::from("Netherlands")))
        );
        assert_eq!(geoip.lookup("200.1.2.3:6881"), None, "an address the database does not cover");
        assert_eq!(geoip.lookup("[2001:db8::1]:6881"), None, "IPv6 against an IPv4 database");
        assert_eq!(geoip.lookup("not an address"), None);
        assert_eq!(geoip.lookup("1.2.3.4"), None, "a peer address always has a port");

        assert_eq!(std::fs::read(dir.join("geoip.mmdb")).unwrap(), mmdb(), "not cached unpacked");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Switched off, or with no URL, nothing is downloaded at all.
    #[test]
    fn a_disabled_lookup_downloads_nothing() {
        let (base, asked) = serve_http(vec![("/db", 200, mmdb())]);
        let env = Environment::at(crate::bittorrent::scratch_dir("geoip-off"));
        let rt = runtime();
        let geoip = GeoIp::new();
        geoip.spawn_load(rt.handle(), &env, &cfg(false, &format!("{base}/db")));
        geoip.spawn_load(rt.handle(), &env, &cfg(true, ""));
        std::thread::sleep(Duration::from_millis(300));
        assert!(asked.lock().unwrap().is_empty(), "asked {asked:?}");
        assert_eq!(geoip.lookup("1.2.3.4:1"), None);
        let _ = std::fs::remove_dir_all(env.get_application_data_path());
    }

    /// A download that is not a database leaves lookups empty rather than
    /// failing anything else.
    #[test]
    fn a_download_that_is_not_a_database_is_not_loaded() {
        let (base, asked) = serve_http(vec![("/db", 200, b"<html>not found</html>".to_vec())]);
        let env = Environment::at(crate::bittorrent::scratch_dir("geoip-junk"));
        let rt = runtime();
        let geoip = GeoIp::new();
        geoip.spawn_load(rt.handle(), &env, &cfg(true, &format!("{base}/db")));
        let start = std::time::Instant::now();
        while asked.lock().unwrap().is_empty() && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(geoip.lookup("1.2.3.4:1"), None);
        let _ = std::fs::remove_dir_all(env.get_application_data_path());
    }

    /// A cache younger than a week is used as it is: no download.
    #[test]
    fn a_fresh_cache_is_used_without_asking() {
        let (base, asked) = serve_http(vec![("/db", 200, b"newer".to_vec())]);
        let dir = crate::bittorrent::scratch_dir("geoip-fresh");
        let cache = dir.join("geoip.mmdb");
        std::fs::write(&cache, b"cached").unwrap();
        let got = runtime().block_on(load_database(client(), &format!("{base}/db"), &cache)).unwrap();
        assert_eq!(got, b"cached");
        assert!(asked.lock().unwrap().is_empty(), "asked {asked:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A week-old cache is refreshed - a plain, not gzipped, file is taken as
    /// it is - and the new copy replaces the old one on disk.
    #[test]
    fn a_stale_cache_is_refreshed() {
        let (base, _) = serve_http(vec![("/db", 200, b"plain database".to_vec())]);
        let dir = crate::bittorrent::scratch_dir("geoip-stale");
        let cache = dir.join("geoip.mmdb");
        std::fs::write(&cache, b"old").unwrap();
        make_stale(&cache);
        let got = runtime().block_on(load_database(client(), &format!("{base}/db"), &cache)).unwrap();
        assert_eq!(got, b"plain database");
        assert_eq!(std::fs::read(&cache).unwrap(), b"plain database");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A failed refresh falls back to the stale cache - a week-old country is
    /// better than none - and with no cache at all it is an error.
    #[test]
    fn a_failed_refresh_falls_back_to_the_stale_cache() {
        let (base, _) = serve_http(vec![("/db", 500, b"down".to_vec())]);
        let dir = crate::bittorrent::scratch_dir("geoip-fallback");
        let cache = dir.join("geoip.mmdb");
        let url = format!("{base}/db");
        let rt = runtime();

        assert!(rt.block_on(load_database(client(), &url, &cache)).is_err(), "nothing to fall back to");

        std::fs::write(&cache, b"old").unwrap();
        make_stale(&cache);
        assert_eq!(rt.block_on(load_database(client(), &url, &cache)).unwrap(), b"old");

        // A proxy configured but unusable is a failed download too, never a
        // reason to go out directly.
        let unusable = reqwest::Proxy::all("not a proxy url").and_then(|p| reqwest::Client::builder().proxy(p).build());
        assert!(unusable.is_err(), "the test needs a client that could not be built");
        assert_eq!(rt.block_on(load_database(unusable, &url, &cache)).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// DB-IP publishes one file a month: the current month is tried first,
    /// and the previous one when this month's is not up yet.
    #[test]
    fn a_month_stamped_url_falls_back_to_last_month() {
        let now = chrono::Utc::now();
        let this = format!("/db-{}.mmdb", now.format("%Y-%m"));
        let last = format!("/db-{}.mmdb", (now - chrono::Duration::days(28)).format("%Y-%m"));
        let last_path: &'static str = Box::leak(last.clone().into_boxed_str());
        let (base, asked) = serve_http(vec![(last_path, 200, b"last month".to_vec())]);

        let url = format!("{base}/db-{{YYYY-MM}}.mmdb");
        let client = client().unwrap();
        let got = runtime().block_on(download(&client, &url)).unwrap();
        assert_eq!(got, b"last month");
        // Four weeks back is still this month on the 29th to the 31st, when
        // the first try is already the right one.
        let expected = if this == last { vec![this] } else { vec![this, last] };
        assert_eq!(*asked.lock().unwrap(), expected);
    }
}
