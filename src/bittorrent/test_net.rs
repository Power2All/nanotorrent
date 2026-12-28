//! Loopback servers for tests: an HTTP server whose every answer the test
//! writes, a BitTorrent tracker built on it, and a SOCKS5 proxy.
//!
//! Each listens on 127.0.0.1 with a port the OS picks, and the proxy refuses
//! to connect anywhere but loopback - so nothing a test does with these can
//! leave the machine, and tests running side by side never share a port.
//! Plain threads rather than tokio, so the same server serves a `#[test]`
//! driving a [`Session`](super::session::Session) and a `#[tokio::test]`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// One request as the server read it.
#[derive(Debug, Clone)]
pub(crate) struct Request {
    /// Path and query, still percent-encoded, as on the request line.
    pub(crate) target: String,
    headers: Vec<(String, String)>,
}

impl Request {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The path, without the query.
    pub(crate) fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or_default()
    }

    /// One query parameter, still encoded.
    pub(crate) fn query(&self, key: &str) -> Option<&str> {
        let (_, q) = self.target.split_once('?')?;
        q.split('&').find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
    }

    /// `Range: bytes=a-b`, inclusive, as asked for.
    pub(crate) fn range(&self) -> Option<(u64, u64)> {
        let (a, b) = self.header("range")?.strip_prefix("bytes=")?.split_once('-')?;
        Some((a.parse().ok()?, b.parse().ok()?))
    }
}

/// A whole response, as raw bytes - so a test can also send one that lies.
pub(crate) fn reply(status: u16, body: &[u8]) -> Vec<u8> {
    let mut out =
        format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())
            .into_bytes();
    out.extend_from_slice(body);
    out
}

/// The answer a well-behaved file server gives: 206 and the range when one was
/// asked for, 200 and everything otherwise, 416 past the end.
pub(crate) fn serve_range(req: &Request, data: &[u8]) -> Vec<u8> {
    match req.range() {
        None => reply(200, data),
        Some((a, b)) if b < data.len() as u64 && a <= b => reply(206, &data[a as usize..=b as usize]),
        Some(_) => reply(416, b""),
    }
}

type Handler = dyn Fn(&Request) -> Vec<u8> + Send + Sync;

/// An HTTP/1.1 server answering every request with whatever `handler` returns,
/// one connection per request.
pub(crate) struct HttpServer {
    pub(crate) addr: SocketAddr,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl HttpServer {
    pub(crate) fn start(handler: impl Fn(&Request) -> Vec<u8> + Send + Sync + 'static) -> HttpServer {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let requests: Arc<Mutex<Vec<Request>>> = Arc::default();
        let handler: Arc<Handler> = Arc::new(handler);
        let log = requests.clone();
        // Left running when the test ends: it holds nothing but its socket,
        // and the process is about to exit.
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let (handler, log) = (handler.clone(), log.clone());
                std::thread::spawn(move || answer(conn, &*handler, &log));
            }
        });
        HttpServer { addr, requests }
    }

    pub(crate) fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    /// Every request so far, in arrival order.
    pub(crate) fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

fn answer(mut conn: TcpStream, handler: &Handler, log: &Mutex<Vec<Request>>) {
    let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match conn.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return,
        }
    }
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.split("\r\n");
    let target = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .unwrap_or_default()
        .to_string();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_string(), v.trim().to_string()))
        .collect();
    let req = Request { target, headers };
    log.lock().unwrap().push(req.clone());
    let out = handler(&req);
    let _ = conn.write_all(&out);
    let _ = conn.shutdown(std::net::Shutdown::Both);
}

/// A BitTorrent HTTP tracker (BEP 3, compact peers per BEP 23) that tells every
/// announcer about everyone else who announced the same info hash.
///
/// Peers are all 127.0.0.1 at the port they announced - which is every peer
/// there can be, in a test.
pub(crate) struct Tracker {
    http: HttpServer,
    hidden: Arc<Mutex<Vec<u16>>>,
}

impl Tracker {
    /// Asking to be announced to every second, so peers find each other
    /// whatever order they arrive in.
    pub(crate) fn start() -> Tracker {
        Tracker::every(1)
    }

    /// Asking to be announced to every `interval` seconds - long, for a test
    /// counting announces that should only happen when asked for.
    pub(crate) fn every(interval: u32) -> Tracker {
        let state: Mutex<HashMap<Vec<u8>, Vec<u16>>> = Mutex::default();
        let hidden: Arc<Mutex<Vec<u16>>> = Arc::default();
        let hide = hidden.clone();
        let http = HttpServer::start(move |req| {
            let (Some(hash), Some(port)) = (
                req.query("info_hash"),
                req.query("port").and_then(|p| p.parse::<u16>().ok()),
            ) else {
                return reply(400, b"");
            };
            // By the bytes: clients escape the same hash differently (case,
            // and which characters), and libtorrent is not librqbit.
            let hash: Vec<u8> = percent_encoding::percent_decode_str(hash).collect();
            let mut swarms = state.lock().unwrap();
            let peers = swarms.entry(hash).or_default();
            if !peers.contains(&port) {
                peers.push(port);
            }
            let mut compact = Vec::new();
            let hidden = hide.lock().unwrap();
            for p in peers.iter().filter(|p| **p != port && !hidden.contains(p)) {
                compact.extend_from_slice(&[127, 0, 0, 1]);
                compact.extend_from_slice(&p.to_be_bytes());
            }
            let mut body = format!("d8:intervali{interval}e5:peers{}:", compact.len()).into_bytes();
            body.extend_from_slice(&compact);
            body.push(b'e');
            reply(200, &body)
        });
        Tracker { http, hidden }
    }

    /// Never hand out the peer at `port`: it can still announce and be told
    /// about everyone else, but nobody can connect to it - a peer behind NAT.
    pub(crate) fn hide(&self, port: u16) {
        self.hidden.lock().unwrap().push(port);
    }

    pub(crate) fn url(&self) -> String {
        self.http.url("/announce")
    }

    /// How many announces have arrived, from anyone.
    pub(crate) fn announces(&self) -> usize {
        self.http.requests().len()
    }
}

/// A SOCKS5 proxy (RFC 1928, no authentication, CONNECT only) that will only
/// connect to loopback, and counts what it carried.
pub(crate) struct Socks5 {
    pub(crate) port: u16,
    connections: Arc<AtomicUsize>,
}

impl Socks5 {
    pub(crate) fn start() -> Socks5 {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections: Arc<AtomicUsize> = Arc::default();
        let count = connections.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let count = count.clone();
                std::thread::spawn(move || {
                    if let Some(upstream) = socks_handshake(&conn) {
                        count.fetch_add(1, Ordering::SeqCst);
                        pipe(conn, upstream);
                    }
                });
            }
        });
        Socks5 { port, connections }
    }

    /// Connections carried through to their destination.
    pub(crate) fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

fn socks_handshake(mut conn: &TcpStream) -> Option<TcpStream> {
    let mut b = [0u8; 2];
    conn.read_exact(&mut b).ok()?;
    let mut methods = vec![0u8; b[1] as usize];
    conn.read_exact(&mut methods).ok()?;
    conn.write_all(&[5, 0]).ok()?;

    let mut req = [0u8; 4];
    conn.read_exact(&mut req).ok()?;
    let host = match req[3] {
        1 => {
            let mut ip = [0u8; 4];
            conn.read_exact(&mut ip).ok()?;
            Ipv4Addr::from(ip).to_string()
        }
        3 => {
            let mut len = [0u8; 1];
            conn.read_exact(&mut len).ok()?;
            let mut name = vec![0u8; len[0] as usize];
            conn.read_exact(&mut name).ok()?;
            String::from_utf8(name).ok()?
        }
        _ => None?,
    };
    let mut port = [0u8; 2];
    conn.read_exact(&mut port).ok()?;
    let port = u16::from_be_bytes(port);
    // Loopback only: whatever a test asks for, nothing leaves the machine.
    let upstream = match host.as_str() {
        "127.0.0.1" | "localhost" if req[1] == 1 => TcpStream::connect(("127.0.0.1", port)).ok(),
        _ => None,
    };
    let code = if upstream.is_some() { 0 } else { 2 };
    conn.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]).ok()?;
    upstream
}

/// Every file under `root` and its bytes, keyed by `/`-joined path below it.
pub(crate) fn tree(root: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn walk(dir: &std::path::Path, base: &std::path::Path, out: &mut std::collections::BTreeMap<String, Vec<u8>>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if e.path().is_dir() {
                walk(&e.path(), base, out);
            } else {
                let rel = e.path().strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/");
                out.insert(rel, std::fs::read(e.path()).unwrap());
            }
        }
    }
    let mut out = Default::default();
    walk(root, root, &mut out);
    out
}

fn pipe(a: TcpStream, b: TcpStream) {
    let (mut a2, mut b2) = (a.try_clone().unwrap(), b.try_clone().unwrap());
    let (mut a, mut b) = (a, b);
    let up = std::thread::spawn(move || {
        let _ = std::io::copy(&mut a2, &mut b2);
        let _ = b2.shutdown(std::net::Shutdown::Write);
    });
    let _ = std::io::copy(&mut b, &mut a);
    let _ = a.shutdown(std::net::Shutdown::Write);
    let _ = up.join();
}
