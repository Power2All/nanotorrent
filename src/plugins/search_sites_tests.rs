//! The search plugin's indexes, each run against a saved copy of what its site
//! answered - trimmed to a couple of results - so the tests never reach the
//! sites themselves.
//!
//! The script is the real one and so are `parse_json`, `parse_xml` and the
//! `regex_*` functions; only `http_request` is a stand-in, answering from the
//! fixture for the address the script was expected to ask. A site that
//! changes its answers breaks its index, not these tests - for that the
//! fixtures are refreshed from the live site.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use serde_json::{Value, json};

use super::tests::test_cfg;
use super::{EXAMPLES, Plugin, api, call_all, declared, discover, grant, load};

/// What the plugin did: the engines it offered, each request it made, every
/// row it handed back and what it saved.
#[derive(Default)]
struct Run {
    /// Each engine's id and categories, as offered.
    offered: Vec<(String, Vec<String>)>,
    /// The categories of the one engine offered, when there is one.
    engine: Value,
    asked: Vec<Value>,
    rows: Vec<Value>,
    data: BTreeMap<String, String>,
    /// The form up now: `[id, title, fields]`, or null once closed.
    form: Value,
}

impl Run {
    fn urls(&self) -> Vec<&str> {
        self.asked.iter().map(|r| r["url"].as_str().unwrap()).collect()
    }

    fn ids(&self) -> Vec<&str> {
        self.offered.iter().map(|(id, _)| id.as_str()).collect()
    }
}

/// Search as the host does: each engine offered that has the category, one
/// after the other, told which it is.
fn ask(plugins: &mut [Plugin], run: &RefCell<Run>, query: &str, category: &str) {
    let offered = run.borrow().offered.clone();
    for (id, categories) in offered {
        if category == "all" || categories.iter().any(|c| c == category) {
            call_all(plugins, "on_search", &[json!(query), json!(category), json!(id)]);
        }
    }
}

/// The search plugin, started with `data` already saved, `site` answering each
/// request and `more` what `search_results` says back: false is a search the
/// user stopped.
fn start(data: &[(&str, &str)], site: impl Fn(&Value) -> Value + Clone + 'static, more: bool) -> (Vec<Plugin>, Rc<RefCell<Run>>) {
    let example = EXAMPLES.iter().find(|e| e.name == "search").expect("search is shipped");
    let (asked_for, unknown) = declared(example.script);
    assert!(unknown.is_empty(), "{unknown:?}");

    // A folder each: the tests run side by side.
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = crate::bittorrent::ScratchDir::new(&format!("plugins-search-{n}"));
    std::fs::write(dir.join("search.lua"), example.script).unwrap();
    let cfg = test_cfg();
    grant(&cfg, "search", &asked_for);

    let run = Rc::new(RefCell::new(Run {
        data: data.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect(),
        ..Run::default()
    }));
    let make = {
        let run = run.clone();
        move |_: &api::Grant| {
            let (r1, r2, r3, r4, r5) = (run.clone(), run.clone(), run.clone(), run.clone(), run.clone());
            let (r6, r7) = (run.clone(), run.clone());
            let site = site.clone();
            let none = |name: &'static str, n| api::HostFn::new(name, n, |_| Ok(Value::Null));
            let mut f = api::regex_functions();
            f.extend([
                api::HostFn::new("parse_json", 1..=1, |a| Ok(serde_json::from_str(a.str(0)?).unwrap_or(Value::Null))),
                api::HostFn::new("parse_xml", 1..=1, |a| Ok(api::xml_value(a.str(0)?).unwrap_or(Value::Null))),
                api::HostFn::new("http_request", 1..=1, move |a| {
                    let request = a.get(0).clone();
                    let answer = site(&request);
                    r1.borrow_mut().asked.push(request);
                    Ok(answer)
                }),
                api::HostFn::new("search_engines", 1..=1, move |a| {
                    let offered: Vec<(String, Vec<String>)> = a
                        .list(0)?
                        .iter()
                        .map(|e| {
                            let categories = e["categories"].as_array().cloned().unwrap_or_default();
                            let mut categories: Vec<String> =
                                categories.iter().filter_map(|c| c.as_str().map(str::to_owned)).collect();
                            categories.sort();
                            (e["id"].as_str().unwrap().to_owned(), categories)
                        })
                        .collect();
                    let mut run = r2.borrow_mut();
                    run.engine = if offered.len() == 1 { json!(offered[0].1) } else { Value::Null };
                    run.offered = offered;
                    Ok(Value::Null)
                }),
                api::HostFn::new("search_results", 1..=1, move |a| {
                    r3.borrow_mut().rows.extend(a.list(0)?.iter().cloned());
                    Ok(json!(more))
                }),
                api::HostFn::new("data_get", 1..=1, move |a| Ok(r4.borrow().data.get(a.str(0)?).map_or(Value::Null, |v| json!(v)))),
                api::HostFn::new("data_set", 2..=2, move |a| {
                    r5.borrow_mut().data.insert(a.str(0)?.to_owned(), a.str(1)?.to_owned());
                    Ok(Value::Null)
                }),
                api::HostFn::new("t", 1..=3, |a| Ok(json!(a.str(0)?))),
                api::HostFn::new("now", 0..=0, |_| Ok(json!(1_800_000_000))),
                none("log", 1..=1),
                none("ui_window", 1..=1),
                none("ui_status", 1..=1),
                none("ui_icon", 1..=1),
                none("ui_configurable", 1..=1),
                api::HostFn::new("ui_form", 3..=3, move |a| {
                    r6.borrow_mut().form = json!([a.str(0)?, a.str(1)?, a.list(2)?]);
                    Ok(Value::Null)
                }),
                api::HostFn::new("ui_form_close", 0..=0, move |_| {
                    r7.borrow_mut().form = Value::Null;
                    Ok(Value::Null)
                }),
                none("ui_show", 0..=0),
            ]);
            f
        }
    };
    let mut plugins = load(make, &cfg, &discover(&dir).unwrap());
    assert_eq!(plugins.len(), 1, "search loads against the functions it declares");
    call_all(&mut plugins, "on_session_start", &[]);
    (plugins, run)
}

/// Search `query` in `category` with only the index `index` switched on, the
/// site answering each address in `answers` with its body and anything else
/// with a 404.
fn search(index: &str, query: &str, category: &str, answers: &[(&str, &str)], more: bool) -> Run {
    let answers: Vec<(String, String)> = answers.iter().map(|(u, b)| ((*u).to_owned(), (*b).to_owned())).collect();
    let site = move |request: &Value| {
        let url = request["url"].as_str().unwrap_or_default();
        match answers.iter().find(|(u, _)| u == url) {
            Some((_, body)) => json!({ "ok": true, "status": 200, "body": body, "error": "", "headers": {} }),
            None => json!({ "ok": false, "status": 404, "body": "", "error": "", "headers": {} }),
        }
    };
    search_with(&[("indexes", index)], query, category, site, more)
}

/// `search`, with `data` saved and `site` answering each request.
fn search_with(data: &[(&str, &str)], query: &str, category: &str, site: impl Fn(&Value) -> Value + Clone + 'static, more: bool) -> Run {
    let (mut plugins, run) = start(data, site, more);
    ask(&mut plugins, &run, query, category);
    drop(plugins);
    Rc::try_unwrap(run).ok().unwrap().into_inner()
}

/// Every request an index makes says who is asking: LimeTorrents
/// turns away a request without a User-Agent, and the others are asked the
/// same way.
fn assert_identified(run: &Run) {
    for request in &run.asked {
        assert_eq!(request["headers"]["User-Agent"], json!("NanoTorrent"), "{request}");
    }
}

/// The start of the magnet link a result for `hash` named `encoded` gets: the
/// hash, the name, then the trackers.
fn magnet_start(hash: &str, encoded: &str) -> String {
    format!("magnet:?xt=urn:btih:{hash}&dn={encoded}&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce")
}

fn assert_link(row: &Value, start: &str) {
    let link = row["link"].as_str().unwrap();
    assert!(link.starts_with(start), "{link}\ndoes not start with\n{start}");
}

#[test]
fn the_pirate_bay_searches_apibay() {
    const URL: &str = "https://apibay.org/q.php?q=ubuntu";
    let fixture = include_str!("search_fixtures/piratebay.json");
    let run = search("piratebay", "ubuntu", "all", &[(URL, fixture)], true);
    assert_eq!(
        run.engine,
        json!(["books", "games", "movies", "music", "pictures", "software", "tv"])
    );
    assert_eq!(run.urls(), [URL]);
    assert_identified(&run);
    assert_eq!(run.rows.len(), 2);
    let first = &run.rows[0];
    assert_eq!(
        (&first["name"], &first["size"], &first["seeds"], &first["leechers"], &first["desc_link"], &first["pub_date"]),
        (
            &json!("Ubuntu 22.04 LTS"),
            &json!(3_654_957_056_i64),
            &json!(34),
            &json!(11),
            &json!("https://thepiratebay.org/description.php?id=59191690"),
            &json!(1_652_877_231),
        )
    );
    assert_link(first, &magnet_start("2C6B6858D61DA9543D4231A71DB4B1C9264B0685", "Ubuntu%2022.04%20LTS"));

    // A category narrows the search; apibay's "nothing found" row is no result.
    let none = r#"[{"id":"0","name":"No results returned","info_hash":"0000000000000000000000000000000000000000"}]"#;
    let tv = "https://apibay.org/q.php?q=ubuntu%20server&cat=205,208,212";
    let run = search("piratebay", "ubuntu server", "tv", &[(tv, none)], true);
    assert_eq!(run.urls(), [tv]);
    assert!(run.rows.is_empty(), "{:?}", run.rows);
}

#[test]
fn torrents_csv_searches_its_api() {
    const URL: &str = "https://torrents-csv.com/service/search?size=100&q=ubuntu";
    let run = search("torrentscsv", "ubuntu", "all", &[(URL, include_str!("search_fixtures/torrentscsv.json"))], true);
    assert_eq!(run.engine, json!([]), "no categories");
    assert_eq!(run.urls(), [URL]);
    assert_identified(&run);
    assert_eq!(run.rows.len(), 2);
    let first = &run.rows[0];
    assert_eq!(
        (&first["name"], &first["size"], &first["seeds"], &first["leechers"], &first["pub_date"]),
        (&json!("Clinton D., Negus C. Ubuntu Linux Bible 11ed 2025"), &json!(8_554_738), &json!(23), &json!(0), &json!(1_784_214_068))
    );
    assert_eq!(first["desc_link"], json!("https://torrents-csv.com/search?q=ubuntu"));
    assert_link(
        first,
        &magnet_start("232cd67eb3ffbd7c37bf9ec3ee887417e5ae1ee6", "Clinton%20D.%2C%20Negus%20C.%20Ubuntu%20Linux%20Bible%2011ed%202025"),
    );
}

#[test]
fn the_internet_archive_searches_items_with_a_torrent() {
    const URL: &str = "https://archive.org/advancedsearch.php?q=%28ubuntu%29%20AND%20btih%3A%2A\
        &fl%5B%5D=identifier&fl%5B%5D=title&fl%5B%5D=item_size&fl%5B%5D=publicdate&rows=100&page=1&output=json";
    let run = search("internetarchive", "ubuntu", "all", &[(URL, include_str!("search_fixtures/internetarchive.json"))], true);
    assert_eq!(run.engine, json!(["books", "movies", "music", "pictures", "software"]));
    assert_eq!(run.urls(), [URL], "two results is a last page");
    assert_identified(&run);
    assert_eq!(run.rows.len(), 2);
    let id = "github.com-aquasecurity-trivy_-_2022-05-20_17-20-44";
    assert_eq!(
        run.rows[0],
        json!({
            "name": id,
            "link": format!("https://archive.org/download/{id}/{id}_archive.torrent"),
            "size": 741_798_893,
            "desc_link": format!("https://archive.org/details/{id}"),
            "pub_date": 1_653_155_022,
        })
    );

    // A category is a media type; a full page asks for the next one.
    let music = "https://archive.org/advancedsearch.php?q=%28ubuntu%29%20AND%20btih%3A%2A%20AND%20mediatype%3A%28audio%20OR%20etree%29\
        &fl%5B%5D=identifier&fl%5B%5D=title&fl%5B%5D=item_size&fl%5B%5D=publicdate&rows=100&page=1&output=json";
    let docs: Vec<Value> = (0..100).map(|i| json!({ "identifier": format!("item{i}"), "title": ["A list"] })).collect();
    let full = json!({ "response": { "docs": docs } }).to_string();
    let run = search("internetarchive", "ubuntu", "music", &[(music, &full)], true);
    assert_eq!(run.urls().len(), 2, "{:?}", run.urls());
    assert!(run.urls()[1].ends_with("&page=2&output=json"));
    assert_eq!((run.rows.len(), &run.rows[0]["name"]), (100, &json!("A list")), "a title sent as a list");

    // A search the user stopped asks for no more pages.
    let run = search("internetarchive", "ubuntu", "music", &[(music, &full)], false);
    assert_eq!(run.urls().len(), 1);
}

#[test]
fn yts_lists_each_quality_of_a_film() {
    const URL: &str = "https://movies-api.accel.li/api/v2/list_movies.json?query_term=night&limit=50&page=1";
    let run = search("yts", "night", "all", &[(URL, include_str!("search_fixtures/yts.json"))], true);
    assert_eq!(run.engine, json!(["movies"]));
    assert_eq!(run.urls(), [URL]);
    assert_identified(&run);
    let names: Vec<&str> = run.rows.iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["Slaughter Night (2026) [720p web]", "Slaughter Night (2026) [1080p web]"]);
    let first = &run.rows[0];
    assert_eq!(
        (&first["size"], &first["seeds"], &first["leechers"], &first["desc_link"], &first["pub_date"]),
        (&json!(682_151_117), &json!(7), &json!(13), &json!("https://yts.pw/movies/slaughter-night-2026"), &json!(1_793_889_828))
    );
    assert_link(
        first,
        &magnet_start("9D2AFC3B48BFDB0D809E9696C4391EDB9B7FD0E5", "Slaughter%20Night%20%282026%29%20%5B720p%20web%5D%20%5BYTS%5D"),
    );

    // Films only: another category is not asked about.
    let run = search("yts", "night", "music", &[], true);
    assert!(run.asked.is_empty());
}

#[test]
fn nyaa_reads_its_search_feed() {
    const URL: &str = "https://nyaa.si/?page=rss&f=0&c=0_0&q=ubuntu";
    let run = search("nyaa", "ubuntu", "all", &[(URL, include_str!("search_fixtures/nyaa.xml"))], true);
    assert_eq!(run.engine, json!(["anime", "books", "movies", "music", "pictures", "software", "tv"]));
    assert_eq!(run.urls(), [URL]);
    assert_identified(&run);
    assert_eq!(
        run.rows,
        [json!({
            "name": "Koha Live CD Release 3 (3.0.4 Ubuntu 9.10 Desktop x86)",
            "link": "https://nyaa.si/download/96659.torrent",
            "size": "624.0 MiB",
            "seeds": 0,
            "leechers": 2,
            "desc_link": "https://nyaa.si/view/96659",
            "pub_date": 1_257_231_780,
        })]
    );

    let anime = "https://nyaa.si/?page=rss&f=0&c=1_0&q=ubuntu";
    assert_eq!(search("nyaa", "ubuntu", "anime", &[], true).urls(), [anime]);
}

#[test]
fn limetorrents_reads_its_search_page() {
    const URL: &str = "https://www.limetorrents.fun/search/all/ubuntu-server/seeds/1/";
    let run = search("limetorrents", "ubuntu server", "all", &[(URL, include_str!("search_fixtures/limetorrents.html"))], true);
    assert_eq!(run.engine, json!(["anime", "games", "movies", "music", "software", "tv"]));
    assert_eq!(run.urls(), [URL], "two results is a last page");
    assert_identified(&run);
    assert_eq!(run.rows.len(), 2, "the header row is not a result");
    let first = &run.rows[0];
    assert_eq!(
        (&first["name"], &first["size"], &first["seeds"], &first["leechers"], &first["desc_link"]),
        (
            &json!("Ubuntu 12 10 Server 64 Bit"),
            &json!("25.32 MB"),
            &json!(1413),
            &json!(34),
            &json!("https://www.limetorrents.fun/Ubuntu-12-10-Server-64-Bit-torrent-3465643.html"),
        )
    );
    assert_link(first, &magnet_start("3A62D2B4A61D474B5AF9150F30EBA41C44D79A05", "Ubuntu%2012%2010%20Server%2064%20Bit"));

    // Entities in a title are undone, and twenty results is a full page, so
    // the next one is asked for - and a missing page ends the search.
    let row = r#"<tr><td class="tdleft"><div class="tt-name"><a href="http://itorrents.net/torrent/97AB9D3B69D751ACCAE671BDC99B9F28099BCDE7.torrent?title=x" rel="nofollow"></a><a href="/Tom-amp-Jerry-torrent-1.html">Tom &amp; Jerry&#039;s &quot;Best&quot;</a></div></td><td class="tdnormal">1 Year+ - in Other</a></td><td class="tdnormal">1.5 GB</td><td class="tdseed">0</td><td class="tdleech">2</td></tr>"#;
    let page = format!("<table>{}</table>", row.repeat(20));
    let movies = "https://www.limetorrents.fun/search/movies/tom/seeds/1/";
    let run = search("limetorrents", "tom", "movies", &[(movies, &page)], true);
    assert_eq!(run.urls(), [movies, "https://www.limetorrents.fun/search/movies/tom/seeds/2/"]);
    assert_eq!(run.rows.len(), 20);
    assert_eq!(run.rows[0]["name"], json!("Tom & Jerry's \"Best\""));
}

#[test]
fn anirena_reads_its_search_page() {
    const URL: &str = "https://www.anirena.com/?q=one%20piece&cat=audio&per_page=100&page=1";
    let run = search("anirena", "one piece", "music", &[(URL, include_str!("search_fixtures/anirena.html"))], true);
    assert_eq!(
        run.engine,
        json!(["anime", "books", "games", "movies", "music", "pictures", "software", "tv"])
    );
    assert_eq!(run.urls(), [URL], "two results is a last page");
    assert_identified(&run);
    let id = "01a1d5e5-2433-7613-bed9-a511803c9846";
    assert_eq!(
        run.rows,
        [
            json!({
                "name": "Ado - ウタの歌 (Uta no Uta)ONE PIECE FILM RED - Ado - UTA'S SONGS ONE PIECE FILM RED [MQA]",
                "link": format!("https://www.anirena.com/torrents/{id}.torrent"),
                "size": "400.9 MB",
                "seeds": 1,
                "leechers": 0,
                "desc_link": format!("https://www.anirena.com/torrent/{id}"),
                "pub_date": 1_794_589_926,
            }),
            json!({
                "name": "Ado - UTA'S SONGS ONE PIECE FILM RED [Dolby Atmos AC-4 IMS]",
                "link": "https://www.anirena.com/torrents/019f74f0-eec1-7a31-bab7-1a38a0e69849.torrent",
                "size": "78.4 MB",
                "seeds": 2,
                "leechers": 0,
                "desc_link": "https://www.anirena.com/torrent/019f74f0-eec1-7a31-bab7-1a38a0e69849",
                "pub_date": 1_784_373_374,
            }),
        ]
    );

    // Games are a sub-category of software; a full page asks for the next.
    let games = "https://www.anirena.com/?q=x&cat=software&sub=game&per_page=100&page=1";
    let row = include_str!("search_fixtures/anirena.html");
    let first = &row[row.find("<tr data-torrent-id=").unwrap()..row.find("</tr>").unwrap() + 5];
    let page = first.repeat(100);
    let run = search("anirena", "x", "games", &[(games, &page)], true);
    assert_eq!(run.urls(), [games, "https://www.anirena.com/?q=x&cat=software&sub=game&per_page=100&page=2"]);
    assert_eq!(run.rows.len(), 100);
}

/// One real search on each site, through the real `http_request`, to see that
/// the shipped engines still read what the sites answer today. Reaches the
/// internet, so it only runs when asked for:
///
/// ```text
/// cargo test live_site_searches -- --ignored --nocapture
/// ```
#[test]
#[ignore = "searches the real sites; run with: cargo test live_site_searches -- --ignored --nocapture"]
fn live_site_searches() {
    let rt = Rc::new(tokio::runtime::Runtime::new().unwrap());
    let client = reqwest::Client::new();
    let mut failed = Vec::new();
    for (name, query, category) in [
        ("piratebay", "ubuntu", "all"),
        ("limetorrents", "ubuntu", "all"),
        ("torrentscsv", "ubuntu", "all"),
        ("internetarchive", "ubuntu", "software"),
        ("yts", "night", "movies"),
        ("nyaa", "ubuntu", "all"),
        ("anirena", "one piece", "music"),
    ] {
        let (rt, client) = (rt.clone(), client.clone());
        let site = move |request: &Value| api::http_request_value(rt.handle(), &client, request).unwrap();
        let run = search_with(&[("indexes", name)], query, category, site, false);
        let named = run.rows.iter().filter(|r| r["name"].as_str().is_some_and(|n| !n.is_empty())).count();
        let linked = run.rows.iter().filter(|r| r["link"].as_str().is_some_and(|l| l.starts_with("magnet:") || l.starts_with("https://"))).count();
        println!("{name:>13}: {} rows, {named} named, {linked} linked; first: {}", run.rows.len(), run.rows.first().unwrap_or(&Value::Null));
        if run.rows.is_empty() || named != run.rows.len() || linked != run.rows.len() {
            failed.push(name);
        }
    }
    assert!(failed.is_empty(), "no usable results from {failed:?}");
}

/// The Torznab index asks the server set under Configure what the window
/// asked, and hands back a row per item that has something to download.
#[test]
fn torznab_asks_the_server_set_under_configure() {
    const FEED: &str = r#"<?xml version="1.0"?>
<rss xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel><title>x</title>
<item><title>Ubuntu 24.04</title><link>http://torznab.invalid/dl/1</link><comments>https://site.invalid/t/1</comments>
  <size>6000000000</size><torznab:attr name="seeders" value="40"/><torznab:attr name="peers" value="45"/>
  <torznab:attr name="magneturl" value="magnet:?xt=urn:btih:aa"/></item>
<item><title>Fedora</title><link>http://torznab.invalid/dl/2</link></item>
<item><title>Nothing to fetch</title></item>
</channel></rss>"#;
    const URL: &str = "http://torznab.invalid/api?t=search&q=ubuntu%2024.04&apikey=k%26y&cat=5000";
    let data = [("indexes", "torznab"), ("url", "http://torznab.invalid/api"), ("apikey", "k&y")];
    let site = |_: &Value| json!({ "ok": true, "status": 200, "body": FEED, "error": "", "headers": {} });
    let run = search_with(&data, "ubuntu 24.04", "tv", site, true);
    assert_eq!(run.engine, json!(["anime", "books", "games", "movies", "music", "software", "tv"]), "all but pictures");
    assert_eq!(run.urls(), [URL]);
    assert_identified(&run);
    assert_eq!(
        run.rows,
        [
            json!({ "name": "Ubuntu 24.04", "link": "magnet:?xt=urn:btih:aa", "size": 6_000_000_000_i64,
                    "seeds": 40, "leechers": 5, "desc_link": "https://site.invalid/t/1" }),
            json!({ "name": "Fedora", "link": "http://torznab.invalid/dl/2", "size": -1,
                    "seeds": -1, "leechers": -1, "desc_link": "" }),
        ]
    );

    // Ticked with no address, it asks nothing rather than a broken URL.
    let run = search_with(&[("indexes", "torznab")], "ubuntu", "all", site, true);
    assert!(run.asked.is_empty());
}

/// Every site is on until Configure says otherwise - Torznab is not, having
/// no server yet - each an engine of its own with its own categories. Saving
/// Configure keeps what was ticked and offers only those.
#[test]
fn configure_chooses_the_indexes_asked() {
    let site = |_: &Value| json!({ "ok": false, "status": 404, "body": "", "error": "", "headers": {} });
    let (mut plugins, run) = start(&[], site, true);
    assert_eq!(
        run.borrow().ids(),
        ["piratebay", "limetorrents", "torrentscsv", "internetarchive", "yts", "nyaa", "anirena"],
        "an engine each"
    );

    ask(&mut plugins, &run, "x", "all");
    let hosts: Vec<String> = run.borrow().urls().iter().map(|u| u.split('/').nth(2).unwrap().to_owned()).collect();
    assert_eq!(
        hosts,
        [
            "apibay.org", "www.limetorrents.fun", "torrents-csv.com", "archive.org",
            "movies-api.accel.li", "nyaa.si", "www.anirena.com"
        ]
    );

    run.borrow_mut().asked.clear();
    ask(&mut plugins, &run, "x", "movies");
    assert_eq!(run.borrow().asked.len(), 6, "all but Torrents.csv, which has no categories");

    call_all(&mut plugins, "on_ui_form", &[json!("settings"), json!({ "yts": "1", "nyaa": "" })]);
    assert_eq!(run.borrow().data["indexes"], "yts");
    assert!(run.borrow().form.is_null(), "saved and closed");
    assert_eq!(run.borrow().ids(), ["yts"]);
    assert_eq!(run.borrow().engine, json!(["movies"]));

    // An engine is told which it is, and asks only its own site.
    run.borrow_mut().asked.clear();
    call_all(&mut plugins, "on_search", &[json!("x"), json!("movies"), json!("nyaa")]);
    assert_eq!(run.borrow().urls(), ["https://nyaa.si/?page=rss&f=0&c=4_0&q=x"]);

    // Nothing ticked is kept as nothing, not read back as the default.
    call_all(&mut plugins, "on_ui_form", &[json!("settings"), json!({})]);
    assert_eq!(run.borrow().data["indexes"], "");
    drop(plugins);
    let (_, run) = start(&[("indexes", "")], site, true);
    assert!(run.borrow().ids().is_empty());
}

/// Configure lists a checkbox per index, with a gear after each one that has
/// settings of its own - AniRena's API key, Torznab's server. The gear puts up that form; saving
/// or cancelling it comes back to the list as it was left, ticks and all.
#[test]
fn an_index_with_settings_has_a_gear() {
    let site = |_: &Value| json!({ "ok": false, "status": 404, "body": "", "error": "", "headers": {} });
    let (mut plugins, run) = start(&[("url", "http://old.invalid/api")], site, true);
    let form = |run: &RefCell<Run>| run.borrow().form.clone();
    let field = |form: &Value, id: &str| form[2].as_array().unwrap().iter().find(|f| f["id"] == id).cloned().unwrap();

    call_all(&mut plugins, "on_ui_configure", &[]);
    let list = form(&run);
    assert_eq!(list[0], "settings");
    let gears: Vec<&str> = list[2]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["configure"] == json!(true))
        .map(|f| f["id"].as_str().unwrap())
        .collect();
    assert_eq!(gears, ["anirena", "torznab"]);

    // Torznab ticked, then its gear: its own form, filled in from what was saved.
    let left = json!({ "piratebay": "", "torznab": "1" });
    call_all(&mut plugins, "on_ui_form_configure", &[json!("settings"), json!("torznab"), left]);
    let own = form(&run);
    assert_eq!((&own[0], &own[1]), (&json!("torznab"), &json!("Torznab (Jackett, Prowlarr)")));
    assert_eq!(field(&own, "url")["value"], "http://old.invalid/api");

    call_all(&mut plugins, "on_ui_form", &[json!("torznab"), json!({ "url": " http://new.invalid/api ", "apikey": "k" })]);
    assert_eq!((run.borrow().data["url"].as_str(), run.borrow().data["apikey"].as_str()), ("http://new.invalid/api", "k"));
    let back = form(&run);
    assert_eq!(back[0], "settings");
    assert_eq!((field(&back, "torznab")["value"].clone(), field(&back, "piratebay")["value"].clone()), (json!("1"), json!("")), "as it was left");
    assert!(!run.borrow().data.contains_key("indexes"), "the list itself is not saved yet");

    // Cancelling an index's form comes back to the list too.
    call_all(&mut plugins, "on_ui_form_configure", &[json!("settings"), json!("torznab"), json!({ "torznab": "1" })]);
    call_all(&mut plugins, "on_ui_form_cancel", &[json!("torznab")]);
    assert_eq!(form(&run)[0], "settings");
    call_all(&mut plugins, "on_ui_form_cancel", &[json!("settings")]);
    assert!(form(&run).is_null());
    assert_eq!(run.borrow().data["url"], "http://new.invalid/api", "a cancelled list keeps what the index saved");
}

/// With an API key set under its gear, AniRena is asked through its API: the
/// key is exchanged for a bearer token (`Authorization: ApiKey`), which
/// searches with a JSON body. Seeds are the best AniRena's tracker or an
/// outside one saw; a row without a magnet link gets the .torrent download.
#[test]
fn anirena_uses_its_api_with_a_key() {
    const TOKEN: &str = "https://www.anirena.com/api/v1/auth/token";
    const SEARCH: &str = "https://www.anirena.com/api/v1/torrents/search";
    let reply = |status: u16, body: &str| {
        json!({ "ok": (200..300).contains(&status), "status": status, "body": body, "error": "", "headers": {} })
    };
    // Each token handed out is T1, T2, ...; `stale` is a token the search refuses.
    let api = |stale: &'static str| {
        let issued = Rc::new(RefCell::new(0));
        move |request: &Value| {
            let auth = request["headers"]["Authorization"].as_str().unwrap_or_default();
            match (request["method"].as_str(), request["url"].as_str().unwrap_or_default()) {
                (Some("POST"), TOKEN) if auth == "ApiKey KEY" => {
                    *issued.borrow_mut() += 1;
                    reply(200, &format!(r#"{{"token":"T{}","token_type":"Bearer","expires_in":3600}}"#, issued.borrow()))
                }
                (Some("POST"), TOKEN) => reply(401, r#"{"ok":false,"error":"Invalid API key."}"#),
                (Some("POST"), SEARCH) if auth == format!("Bearer {stale}") => reply(401, r#"{"ok":false}"#),
                (Some("POST"), SEARCH) if auth.starts_with("Bearer T") => {
                    reply(200, include_str!("search_fixtures/anirena_api.json"))
                }
                _ => reply(404, ""),
            }
        }
    };
    let keyed = [("indexes", "anirena"), ("anirena_key", "KEY")];

    let run = search_with(&keyed, "say \"hi\"", "games", api("none"), true);
    assert_eq!(run.urls(), [TOKEN, SEARCH]);
    assert_identified(&run);
    assert_eq!(
        run.asked[1]["body"],
        r#"{"q":"say \u0022hi\u0022","category":"software","sub_category":"game","per_page":100,"page":1}"#
    );
    assert_eq!(run.asked[1]["headers"]["Content-Type"], "application/json");
    assert_eq!(
        run.rows,
        [
            json!({
                "name": "[ExampleSubs] Example Anime - 01 (1080p)",
                "link": "magnet:?xt=urn:btih:aabbccddeeff00112233445566778899aabbccdd",
                "size": "1.4 GB", "seeds": 120, "leechers": 9,
                "desc_link": "https://www.anirena.com/torrent/01936b2e-5f7a-7c3d-9e4f-2a1b3c4d5e6f",
                "pub_date": 1_768_069_325,
            }),
            json!({
                "name": "Example Game & Patch",
                "link": "https://www.anirena.com/torrents/01936b2e-5f7a-7c3d-9e4f-000000000002.torrent",
                "size": "300 MB", "seeds": 5, "leechers": 1,
                "desc_link": "https://www.anirena.com/torrent/01936b2e-5f7a-7c3d-9e4f-000000000002",
                "pub_date": 1_768_000_000,
            }),
        ],
        "and not the row whose id is not an id"
    );

    // A token refused mid-search is replaced once, and the search goes on.
    let run = search_with(&keyed, "x", "all", api("T1"), true);
    assert_eq!(run.urls(), [TOKEN, SEARCH, TOKEN, SEARCH]);
    assert_eq!(run.asked[3]["headers"]["Authorization"], "Bearer T2");
    assert_eq!(run.rows.len(), 2);
    assert_eq!(run.asked[3]["body"], r#"{"q":"x","per_page":100,"page":1}"#, "no category for all");

    // A key it refuses: the search pages instead, as with no key at all.
    let run = search_with(&[("indexes", "anirena"), ("anirena_key", "WRONG")], "x", "all", api("none"), true);
    assert_eq!(run.urls(), [TOKEN, "https://www.anirena.com/?q=x&per_page=100&page=1"]);
}
