// Port of the update checker (src/picotorrent/updatechecker.cpp) and
// bittorrent/semver.hpp version comparison.
//
// The original polled api.picotorrent.org for `{version, url}`. That host is
// gone, so this asks GitHub's releases API instead and reads GitHub's shape:
// `tag_name` and `html_url`. `/releases/latest` never returns drafts or
// prereleases, so anything it hands back is a real release.

use std::sync::{Arc, Mutex};

use crate::core::configuration::Configuration;

/// Where "is there a newer release?" is asked.
///
/// A constant, not a setting. It used to be `update_checks.url`, editable in
/// Preferences, in the web drawer and from the command line - which made the
/// host that answers that question, and supplies the download link the update
/// dialog then offers, something anyone with access to the settings could
/// change. A settings file could carry it too: `write_value` writes any key
/// already in the table, so the import path was a way in even after the
/// control was taken off the surfaces.
///
/// A fork that wants its own releases changes this line and rebuilds, which is
/// the same trust boundary as the rest of the binary.
const RELEASES_URL: &str = "https://api.github.com/repos/Power2All/nanotorrent/releases/latest";

pub struct UpdateInfo {
    pub version: String,
    pub url: String,
}

/// What a finished check found.
///
/// The check used to write the slot only when there was something newer, which
/// is all the startup check needs. A check the user asked for has to be able to
/// say "you are up to date" and "I could not reach GitHub" as well - a menu
/// item that silently does nothing four times out of five is worse than none.
pub struct Report {
    pub update: Option<UpdateInfo>,
    pub error: Option<String>,
    /// True when this came from Help > Check for update. Only then are the
    /// quiet outcomes worth showing: nobody wants "no update available" every
    /// time the application opens.
    pub manual: bool,
}

/// Where a finished check leaves its [`Report`]. The UI polls it.
pub type Slot = Arc<Mutex<Option<Report>>>;

/// Compare dotted version strings, e.g. "0.26.0" < "0.27.1".
fn is_newer(remote: &str, local: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> {
        s.trim_start_matches('v')
            .split('.')
            .map(|p| {
                p.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse()
                    .unwrap_or(0)
            })
            .collect()
    };

    // Padded to one length, so "0.1" and "0.1.0" compare equal; after that a
    // Vec compares component by component, which is exactly version order.
    let (mut r, mut l) = (parse(remote), parse(local));
    let len = r.len().max(l.len());
    r.resize(len, 0);
    l.resize(len, 0);
    r > l
}

/// Where "Download" should send whoever is running *this* build.
///
/// A Microsoft Store copy must not be pointed at the GitHub release page. The
/// NSIS installer does not upgrade an MSIX install - it cannot see it - so
/// running it leaves two NanoTorrents on the machine, each with its own
/// settings folder, and the one on the Start menu is then a coin toss. Windows
/// tells a packaged process its own package family name, so send that one to
/// its own Store page and leave every other install pointed at the release it
/// came from.
///
/// Nothing is suppressed either way: a Store user still learns that a new
/// version exists, they are just sent somewhere that upgrades what they have.
fn download_url(release_url: String, package_family: Option<String>) -> String {
    match package_family {
        Some(pfn) => format!("ms-windows-store://pdp/?PFN={pfn}"),
        None => release_url,
    }
}

/// Spawns the update check on the session's tokio runtime; the result is
/// delivered through the shared slot which the UI polls.
pub fn check(handle: &tokio::runtime::Handle, cfg: &Configuration, slot: Slot, manual: bool) {
    check_at(RELEASES_URL, handle, cfg, slot, manual);
}

/// [`check`], asking `url` - which is [`RELEASES_URL`] everywhere but a test,
/// where it is a server on loopback rather than GitHub.
pub(crate) fn check_at(
    url: &'static str,
    handle: &tokio::runtime::Handle,
    cfg: &Configuration,
    slot: Slot,
    manual: bool,
) {
    // The preference governs the check at startup. Asking for one from the
    // menu is an explicit request and runs either way - otherwise the menu
    // item would appear to do nothing for anyone who turned the setting off.
    if !manual && !cfg.get_bool("update_checks.enabled") {
        return;
    }

    // A version dismissed with "Ignore this update" stays dismissed for the
    // automatic check only. Asking directly overrides it.
    let ignored = if manual {
        String::new()
    } else {
        cfg.get_string("update_checks.ignored_version")
            .unwrap_or_default()
    };

    // Built out here, not inside the task: `cfg` is a borrow and the task is
    // 'static. Through the proxy when one is set - someone who routes their
    // torrents through a proxy did not mean to exempt a request to GitHub that
    // goes out from their own address every time the app starts.
    let client = match crate::core::http::client(cfg) {
        Ok(c) => c,
        Err(err) => {
            report(&slot, None, Some(err.to_string()), manual);
            return;
        }
    };

    handle.spawn(async move {
        let json = match fetch(client, url).await {
            Ok(j) => j,
            Err(err) => {
                report(&slot, None, Some(err), manual);
                return;
            }
        };

        // Release tags are conventionally "v0.1.2"; carry the bare number so the
        // UI's own "v" prefix doesn't double up.
        let version = json
            .get("tag_name")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim_start_matches('v')
            .to_string();
        let dl_url = download_url(
            // Opened with the system's handler, so only ever a GitHub page:
            // never a file:// path or a program, whatever the reply says.
            json.get("html_url")
                .and_then(|v| v.as_str())
                .filter(|u| u.starts_with("https://github.com/"))
                .unwrap_or("https://github.com/Power2All/nanotorrent/releases")
                .to_string(),
            crate::core::environment::package_family_name(),
        );

        if !version.is_empty()
            && version != ignored
            && is_newer(&version, crate::buildinfo::version())
        {
            tracing::info!("update available: {version} ({dl_url})");
            report(
                &slot,
                Some(UpdateInfo {
                    version,
                    url: dl_url,
                }),
                None,
                manual,
            );
        } else {
            report(&slot, None, None, manual);
        }
    });
}

/// The latest release, as GitHub describes it.
async fn fetch(client: reqwest::Client, url: &str) -> Result<serde_json::Value, String> {
    let response = client
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|err| crate::core::http::describe(&err))?;

    // A repo with no releases yet answers 404, and an over-quota client gets
    // 403 - both come back as JSON that would otherwise parse into "no new
    // version", which is right but silent. Say which it was.
    let status = response.status();
    if !status.is_success() {
        tracing::info!("update check: {url} returned {status}");
        return Err(format!("{url} returned {status}"));
    }

    response.json().await.map_err(|err| err.to_string())
}

/// Leave a report in the slot, unless the automatic check found nothing worth
/// saying - the UI would only have to throw that away.
fn report(slot: &Slot, update: Option<UpdateInfo>, error: Option<String>, manual: bool) {
    if !manual && update.is_none() {
        return;
    }
    if let Ok(mut slot) = slot.lock() {
        *slot = Some(Report {
            update,
            error,
            manual,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// A settings database and a runtime to check on, and a loopback server
    /// answering `/latest` with `status` and `body` in place of GitHub.
    struct Rig {
        cfg: Configuration,
        rt: tokio::runtime::Runtime,
        url: &'static str,
        asked: Arc<Mutex<Vec<String>>>,
    }

    impl Rig {
        fn new(status: u16, body: &str) -> Rig {
            let db = Arc::new(crate::core::database::Database::open_in_memory().unwrap());
            db.migrate().unwrap();
            let (base, asked) =
                crate::core::geoip::serve_http(vec![("/latest", status, body.as_bytes().to_vec())]);
            Rig {
                cfg: Configuration::new(db),
                rt: tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
                    .unwrap(),
                // `check_at` takes the URL for the life of the task it spawns.
                url: Box::leak(format!("{base}/latest").into_boxed_str()),
                asked,
            }
        }

        /// Run one check and wait for its report. `None` when the server was
        /// asked and no report followed - or when nothing was asked at all.
        fn check(&self, manual: bool) -> Option<Report> {
            let slot: Slot = Arc::new(Mutex::new(None));
            let before = self.asked.lock().unwrap().len();
            check_at(self.url, self.rt.handle(), &self.cfg, slot.clone(), manual);
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(10) {
                if let Some(report) = slot.lock().unwrap().take() {
                    return Some(report);
                }
                // Asked and not reported: give the task the moment it needs
                // to finish, so a report it was going to write is seen.
                if self.asked.lock().unwrap().len() > before && start.elapsed() > Duration::from_millis(500) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            slot.lock().unwrap().take()
        }

        fn requests(&self) -> usize {
            self.asked.lock().unwrap().len()
        }
    }

    const NEWER: &str = r#"{"tag_name":"v999.0.0","html_url":"https://github.com/example/releases/v999.0.0"}"#;

    /// A newer release is reported with its bare version - no "v", the UI
    /// adds its own - and the page it came from.
    #[test]
    fn a_newer_release_is_reported_with_its_page() {
        let rig = Rig::new(200, NEWER);
        for manual in [false, true] {
            let report = rig.check(manual).expect("a newer release went unreported");
            let update = report.update.expect("no update in the report");
            assert_eq!(update.version, "999.0.0");
            assert_eq!(update.url, "https://github.com/example/releases/v999.0.0");
            assert!(report.error.is_none());
            assert_eq!(report.manual, manual);
        }
    }

    /// A release with no page of its own - or one that is not a GitHub page,
    /// which the Download button would hand to the system to open - still
    /// offers somewhere to go: the releases page.
    #[test]
    fn a_release_without_a_github_page_points_at_the_releases() {
        for reply in [r#"{"tag_name":"999.1"}"#, r#"{"tag_name":"999.1","html_url":"file:///C:/Windows/notepad.exe"}"#] {
            let rig = Rig::new(200, reply);
            let update = rig.check(true).and_then(|r| r.update).expect("not reported");
            assert_eq!(update.url, "https://github.com/Power2All/nanotorrent/releases");
        }
    }

    /// "Ignore this update" quiets the automatic check for that version only;
    /// asking from the menu still reports it.
    #[test]
    fn an_ignored_version_is_ignored_only_by_the_automatic_check() {
        let rig = Rig::new(200, NEWER);
        rig.cfg.set("update_checks.ignored_version", &"999.0.0");
        assert!(rig.check(false).is_none(), "the ignored version was offered at startup");
        assert_eq!(rig.requests(), 1, "the check did not run at all");
        let report = rig.check(true).expect("the menu check said nothing");
        assert_eq!(report.update.map(|u| u.version).as_deref(), Some("999.0.0"));
    }

    /// Up to date: the startup check stays silent, the menu check says so -
    /// a report with neither an update nor an error.
    #[test]
    fn being_up_to_date_is_said_only_when_asked() {
        let tag = format!(r#"{{"tag_name":"v{}"}}"#, crate::buildinfo::version());
        let rig = Rig::new(200, &tag);
        assert!(rig.check(false).is_none(), "the startup check reported nothing new");
        let report = rig.check(true).expect("the menu check said nothing");
        assert!(report.update.is_none() && report.error.is_none());
        assert!(report.manual);
    }

    /// A refusal from the server - no releases yet, or over quota - is an
    /// error naming the status when asked for, and silence at startup.
    #[test]
    fn a_failed_check_is_reported_only_when_asked() {
        let rig = Rig::new(403, r#"{"message":"rate limited"}"#);
        assert!(rig.check(false).is_none(), "the startup check reported a failure");
        let report = rig.check(true).expect("the menu check said nothing");
        let error = report.error.expect("no error in the report");
        assert!(error.contains("403"), "{error}");
        assert!(report.update.is_none());
    }

    /// An answer that is not JSON is an error too, not "up to date".
    #[test]
    fn an_answer_that_is_not_json_is_an_error() {
        let rig = Rig::new(200, "<html>a captive portal</html>");
        let report = rig.check(true).expect("the menu check said nothing");
        assert!(report.error.is_some(), "a non-JSON answer read as up to date");
    }

    /// Turned off, the startup check asks nothing at all - not even once. The
    /// menu still works: it is an explicit request.
    #[test]
    fn a_disabled_check_does_not_ask() {
        let rig = Rig::new(200, NEWER);
        rig.cfg.set("update_checks.enabled", &false);
        assert!(rig.check(false).is_none());
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(rig.requests(), 0, "a disabled check still went out");
        assert!(rig.check(true).is_some_and(|r| r.update.is_some()));
    }

    /// A proxy that is configured but unusable fails the check rather than
    /// letting it go out directly - around the proxy the user set up.
    #[test]
    fn an_unusable_proxy_fails_the_check_instead_of_going_direct() {
        let rig = Rig::new(200, NEWER);
        rig.cfg.set("libtorrent.proxy_type", &2i64);
        rig.cfg.set("libtorrent.proxy_host", &"not a host name");
        rig.cfg.set("libtorrent.proxy_port", &1080i64);
        let report = rig.check(true).expect("the menu check said nothing");
        assert!(report.error.is_some(), "the check went out anyway");
        assert!(report.update.is_none());
        assert_eq!(rig.requests(), 0, "the check went around the proxy");
    }

    #[test]
    fn compares_releases() {
        assert!(is_newer("0.1.2", "0.1.1"));
        assert!(is_newer("0.2.0", "0.1.9"));
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(!is_newer("0.1.1", "0.1.1"));
        assert!(!is_newer("0.1.0", "0.1.1"));

        // GitHub tags carry a "v"; a shorter tag is not automatically older.
        assert!(is_newer("v0.1.2", "0.1.1"));
        assert!(is_newer("0.2", "0.1.9"));
        assert!(!is_newer("0.1", "0.1.0"));

        // Trailing junk on a component must not read as a bump.
        assert!(!is_newer("0.1.1-rc1", "0.1.1"));
    }

    /// The whole point of `download_url`: an MSIX install sent to the GitHub
    /// release page ends up with a second NanoTorrent beside it rather than an
    /// upgraded one.
    #[test]
    fn a_store_install_is_sent_to_the_store() {
        let release = String::from("https://github.com/Power2All/nanotorrent/releases/tag/v0.3.1");

        assert_eq!(download_url(release.clone(), None), release);
        assert_eq!(
            download_url(
                release,
                Some(String::from("Power2All.NanoTorrent_jsrm4ke13n4c4"))
            ),
            "ms-windows-store://pdp/?PFN=Power2All.NanoTorrent_jsrm4ke13n4c4"
        );
    }
}
