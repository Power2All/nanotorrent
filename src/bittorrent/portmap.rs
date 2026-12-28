//! NAT-PMP (RFC 6886) and PCP (RFC 6887): asking the router for a port the way
//! routers that do not speak UPnP understand - Apple's, and many firewalls that
//! offer PCP or NAT-PMP instead of, or as well as, UPnP. The engine does UPnP
//! (vendor patch 0039); this runs beside it, on the same switch, for the same
//! ports.
//!
//! Over IPv4, PCP first, because it is the current protocol. A router that
//! only knows NAT-PMP answers a PCP request in NAT-PMP's own format with
//! "unsupported version" (RFC 6887 section 9), which is the cue to fall back.
//!
//! Over IPv6 there is no NAT to map through, but a home router's firewall
//! still turns away connections nobody inside started; PCP asks it to let
//! them in to this computer's own address (RFC 6887 section 11.2). NAT-PMP
//! has no IPv6 form. A router that does UPnP rather than PCP may offer the
//! same through IGDv2's IPv6 firewall service instead - a "pinhole" per port -
//! which is asked for beside PCP, so either kind of router opens.
//!
//! A router that answers neither is asked again five minutes later rather
//! than every renewal. Mappings are leased for two minutes and renewed every
//! one, like the engine's UPnP leases, so a client that disappears does not
//! leave a port open for long; and they are deleted (lifetime 0) when the
//! session stops - which is also what happens when the switch is turned off.

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use tokio::net::UdpSocket;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proto {
    Tcp,
    Udp,
}

impl Proto {
    fn natpmp_opcode(self) -> u8 {
        match self {
            Proto::Udp => 1,
            Proto::Tcp => 2,
        }
    }

    fn ip_protocol(self) -> u8 {
        match self {
            Proto::Tcp => 6,
            Proto::Udp => 17,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Proto::Tcp => "TCP",
            Proto::Udp => "UDP",
        }
    }
}

/// The server port, for both protocols.
const SERVER_PORT: u16 = 5351;
/// Seconds a mapping is asked for; renewed at half.
const LIFETIME: u32 = 120;
/// How long to leave a router that answered nothing before asking again.
const QUIET: Duration = Duration::from_secs(300);
/// A public IPv6 address, only ever `connect`ed to - which sends nothing - so
/// the system says which of this computer's addresses it would use outside.
const OUTSIDE_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888);

/// What a router said to one request.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Mapped { external: u16, lifetime: u32 },
    /// A NAT-PMP router turning down a PCP request: ask it in NAT-PMP.
    OldRouter,
    Refused(u16),
}

/// A PCP MAP request (RFC 6887 sections 7.1 and 11.1), suggesting the same
/// port outside as inside. An IPv4 client goes in IPv4-mapped; the suggested
/// outside address is "any" of the client's own family.
fn pcp_request(proto: Proto, port: u16, lifetime: u32, client: IpAddr, nonce: [u8; 12]) -> [u8; 60] {
    let (client, any) = match client {
        IpAddr::V4(v4) => (v4.to_ipv6_mapped(), Ipv4Addr::UNSPECIFIED.to_ipv6_mapped()),
        IpAddr::V6(v6) => (v6, Ipv6Addr::UNSPECIFIED),
    };
    let mut b = [0u8; 60];
    b[0] = 2; // version
    b[1] = 1; // MAP, a request
    b[4..8].copy_from_slice(&lifetime.to_be_bytes());
    b[8..24].copy_from_slice(&client.octets());
    b[24..36].copy_from_slice(&nonce);
    b[36] = proto.ip_protocol();
    b[40..42].copy_from_slice(&port.to_be_bytes());
    b[42..44].copy_from_slice(&port.to_be_bytes());
    b[44..60].copy_from_slice(&any.octets());
    b
}

/// The answer to [`pcp_request`], if `b` is one - the same nonce, protocol and
/// port, so a stray or stale datagram is not mistaken for it.
fn read_pcp(b: &[u8], proto: Proto, port: u16, nonce: [u8; 12]) -> Option<Answer> {
    if b.first() == Some(&0) {
        return Some(Answer::OldRouter);
    }
    if b.len() < 60 || b[0] != 2 || b[1] != 0x81 {
        return None;
    }
    if b[24..36] != nonce || b[36] != proto.ip_protocol() || u16::from_be_bytes([b[40], b[41]]) != port {
        return None;
    }
    if b[3] != 0 {
        return Some(Answer::Refused(u16::from(b[3])));
    }
    Some(Answer::Mapped {
        external: u16::from_be_bytes([b[42], b[43]]),
        lifetime: u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
    })
}

/// A NAT-PMP mapping request (RFC 6886 section 3.3).
fn natpmp_request(proto: Proto, port: u16, lifetime: u32) -> [u8; 12] {
    let mut b = [0u8; 12];
    b[1] = proto.natpmp_opcode();
    b[4..6].copy_from_slice(&port.to_be_bytes());
    b[6..8].copy_from_slice(&port.to_be_bytes());
    b[8..12].copy_from_slice(&lifetime.to_be_bytes());
    b
}

fn read_natpmp(b: &[u8], proto: Proto, port: u16) -> Option<Answer> {
    if b.len() < 16 || b[0] != 0 || b[1] != 128 + proto.natpmp_opcode() {
        return None;
    }
    if u16::from_be_bytes([b[8], b[9]]) != port {
        return None;
    }
    let result = u16::from_be_bytes([b[2], b[3]]);
    if result != 0 {
        return Some(Answer::Refused(result));
    }
    Some(Answer::Mapped {
        external: u16::from_be_bytes([b[10], b[11]]),
        lifetime: u32::from_be_bytes([b[12], b[13], b[14], b[15]]),
    })
}

/// Send `request` until something `read` accepts comes back: 250 ms, then
/// doubling (RFC 6886 section 3.1), four tries - a router on the LAN answers
/// in milliseconds or not at all.
async fn ask(sock: &UdpSocket, request: &[u8], read: impl Fn(&[u8]) -> Option<Answer>) -> Option<Answer> {
    let mut wait = Duration::from_millis(250);
    let mut buf = [0u8; 1100];
    for _ in 0..4 {
        sock.send(request).await.ok()?;
        let until = tokio::time::Instant::now() + wait;
        loop {
            match tokio::time::timeout_at(until, sock.recv(&mut buf)).await {
                Ok(Ok(n)) => {
                    if let Some(answer) = read(&buf[..n]) {
                        return Some(answer);
                    }
                }
                // ICMP port unreachable, on a connected socket: no server.
                Ok(Err(_)) => return None,
                Err(_) => break,
            }
        }
        wait *= 2;
    }
    None
}

struct Mapping {
    proto: Proto,
    port: u16,
    nonce: [u8; 12],
    /// The router's last word on it, so only a change is logged.
    last: Option<Answer>,
}

impl Mapping {
    fn held(&self) -> bool {
        matches!(self.last, Some(Answer::Mapped { .. }))
    }
}

/// The gateway of one address family, and how to talk to it.
struct Router {
    /// Connected to the gateway: only its answers arrive, and a gateway with
    /// nothing on the port says so with an ICMP error instead of silence.
    sock: UdpSocket,
    /// The address mapped to: what the router sees the requests come from.
    client: IpAddr,
    gateway: SocketAddr,
    /// IPv4 only: NAT-PMP has no IPv6 form.
    natpmp: bool,
}

impl Router {
    async fn v4() -> Option<Router> {
        let gateway = gateway_v4()?;
        let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok()?;
        sock.connect((gateway, SERVER_PORT)).await.ok()?;
        let client = sock.local_addr().ok()?.ip();
        Some(Router { sock, client, gateway: (gateway, SERVER_PORT).into(), natpmp: true })
    }

    /// The default router's PCP server, asked from the address this computer
    /// uses outside.
    async fn v6(outside: Outside6) -> Option<Router> {
        let sock = UdpSocket::bind(SocketAddrV6::new(outside.client, 0, 0, 0)).await.ok()?;
        let gateway = SocketAddr::V6(outside.gateway(SERVER_PORT));
        sock.connect(gateway).await.ok()?;
        Some(Router { sock, client: IpAddr::V6(outside.client), gateway, natpmp: false })
    }

    fn speaks(&self) -> &'static str {
        if self.natpmp { "PCP or NAT-PMP" } else { "PCP" }
    }
}

/// What opening the IPv6 firewall needs: the address this computer uses
/// outside - not the link-local one it would pick to reach a link-local
/// router, which is no use to a peer - and the IPv6 default router, with the
/// zone a link-local router's address is useless without.
#[derive(Clone, Copy)]
struct Outside6 {
    client: Ipv6Addr,
    router: Ipv6Addr,
    scope: u32,
}

impl Outside6 {
    fn find() -> Option<Outside6> {
        let (router, scope) = gateway_v6()?;
        let probe = std::net::UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).ok()?;
        probe.connect((OUTSIDE_V6, 53)).ok()?;
        let IpAddr::V6(client) = probe.local_addr().ok()?.ip() else { return None };
        if client.is_loopback() || client.is_unspecified() || client.is_unicast_link_local() {
            return None;
        }
        let scope = if router.is_unicast_link_local() { scope } else { 0 };
        Some(Outside6 { client, router, scope })
    }

    fn gateway(&self, port: u16) -> SocketAddrV6 {
        SocketAddrV6::new(self.router, port, 0, self.scope)
    }
}

type Stopped = Shared<BoxFuture<'static, ()>>;

/// Keep `ports` mapped on the default gateways, IPv4 and IPv6, until
/// `stopped` completes, then delete them.
///
/// `turn` is the session's: one runner at a time holds it, from before its
/// first request to after its last delete, so a runner for the session a
/// settings change starts does not ask for a mapping that the stopping one's
/// delete then takes away again.
pub async fn run(
    ports: Vec<(Proto, u16)>,
    stopped: impl Future<Output = ()> + Send + 'static,
    turn: Arc<tokio::sync::Mutex<()>>,
) {
    let stopped: Stopped = stopped.boxed().shared();
    let outside = Outside6::find();
    let v6 = match outside {
        Some(outside) => Router::v6(outside).await,
        None => None,
    };
    let routers: Vec<Router> = [Router::v4().await, v6].into_iter().flatten().collect();
    if routers.is_empty() {
        tracing::info!("port mapping: no default gateway to ask (NAT-PMP/PCP)");
        return;
    }
    let pinholes = outside.map(|outside| (outside, Box::new(find_firewall) as Finder));
    serve(routers, pinholes, ports, stopped, turn).await;
}

/// How the IPv6 firewall service is looked for: SSDP outside tests.
type Finder = Box<dyn Fn(Outside6) -> BoxFuture<'static, Option<Igd>> + Send + Sync>;

async fn serve(
    routers: Vec<Router>,
    pinholes: Option<(Outside6, Finder)>,
    ports: Vec<(Proto, u16)>,
    stopped: Stopped,
    turn: Arc<tokio::sync::Mutex<()>>,
) {
    let _turn = tokio::select! {
        held = turn.lock() => held,
        _ = stopped.clone() => return,
    };
    let pinholes = async {
        if let Some((outside, find)) = &pinholes {
            keep_pinholes(*outside, find, &ports, stopped.clone()).await;
        }
    };
    futures::future::join(
        futures::future::join_all(routers.iter().map(|r| keep(r, &ports, stopped.clone()))),
        pinholes,
    )
    .await;
}

async fn keep(router: &Router, ports: &[(Proto, u16)], stopped: Stopped) {
    let gateway = router.gateway;
    let wanted: Vec<String> = ports.iter().map(|(p, n)| format!("{} {n}", p.name())).collect();
    tracing::info!(
        "port mapping: asking {gateway} ({}) to forward {} to {}",
        router.speaks(),
        wanted.join(", "),
        router.client
    );
    let mut maps: Vec<Mapping> = ports
        .iter()
        .map(|&(proto, port)| {
            let mut nonce = [0u8; 12];
            rand::fill(&mut nonce[..]);
            Mapping { proto, port, nonce, last: None }
        })
        .collect();
    let mut pcp = true;
    let mut spoke = false;
    let mut said_silent = false;

    loop {
        let round = async {
            let mut answered = false;
            for m in &mut maps {
                let mut answer = map(router, &mut pcp, m, LIFETIME).await;
                answered |= answer.is_some();
                // The lifetime counts down between renewals: not a change.
                if let Some(Answer::Mapped { lifetime, .. }) = &mut answer {
                    *lifetime = 0;
                }
                if answer != m.last {
                    let how = match (pcp, router.client) {
                        (false, _) => "NAT-PMP",
                        (true, IpAddr::V4(_)) => "PCP",
                        (true, IpAddr::V6(_)) => "PCP (IPv6)",
                    };
                    let what = m.proto.name();
                    match &answer {
                        Some(Answer::Mapped { external, .. }) if *external == m.port => {
                            tracing::info!("{how}: the router forwards {what} {} here", m.port)
                        }
                        Some(Answer::Mapped { external, .. }) => tracing::warn!(
                            "{how}: the router offered {what} {external} for {}, not the port peers are told",
                            m.port
                        ),
                        Some(Answer::Refused(code)) => {
                            tracing::warn!("{how}: the router refused {what} {} (result {code})", m.port)
                        }
                        _ if m.held() => tracing::info!("{how}: the router no longer forwards {what} {}", m.port),
                        _ => {}
                    }
                    m.last = answer;
                }
                if !answered {
                    break; // a silent router is silent for every port
                }
            }
            answered
        };
        let answered = tokio::select! {
            answered = round => answered,
            _ = stopped.clone() => break,
        };
        if answered && !spoke {
            spoke = true;
            tracing::info!("port mapping: {gateway} answers in {}", if pcp { "PCP" } else { "NAT-PMP" });
        } else if !answered && !spoke && !said_silent {
            said_silent = true;
            tracing::info!("port mapping: {gateway} does not answer {}; asking again every 5 minutes", router.speaks());
        }
        let pause = if answered { Duration::from_secs(u64::from(LIFETIME / 2)) } else { QUIET };
        tokio::select! {
            _ = stopped.clone() => break,
            _ = tokio::time::sleep(pause) => {}
        }
    }

    // Lifetime 0 deletes (RFC 6886 3.4, RFC 6887 15). Every port, not only
    // those known held: a stop in the middle of a round can leave a mapping
    // the router made and never got to say so. Best effort: the lease runs
    // out on its own if this does not get through.
    if spoke {
        for m in &maps {
            let _ = map(router, &mut pcp, m, 0).await;
        }
    }
}

/// UPnP's IPv6 firewall service (IGDv2), found by SSDP like the engine's
/// IPv4 one.
const FIREWALL_V6: &str = "urn:schemas-upnp-org:service:WANIPv6FirewallControl:1";

/// A router's IPv6 firewall service, and the two ways to reach it.
struct Igd {
    /// From the router's description, which was fetched over IPv4.
    control: url::Url,
    v4: SocketAddr,
    /// The same port at the IPv6 default router, tried first: miniupnpd, for
    /// one, opens a pinhole only to the address that asked over IPv6.
    v6: SocketAddr,
}

impl Igd {
    async fn ask(&self, action: &str, args: &str, client: Ipv6Addr) -> Result<String, String> {
        match soap(self.v6, Some(IpAddr::V6(client)), &self.control, action, args).await {
            Ok(reply) => Ok(reply),
            Err(over_v6) => soap(self.v4, None, &self.control, action, args)
                .await
                .map_err(|over_v4| format!("{over_v6}; over IPv4, {over_v4}")),
        }
    }
}

fn find_firewall(outside: Outside6) -> BoxFuture<'static, Option<Igd>> {
    async move {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        librqbit_upnp::discover_once(&tx, FIREWALL_V6, Duration::from_secs(3), None).await.ok()?;
        drop(tx);
        while let Some(found) = rx.recv().await {
            let Ok(root) = librqbit_upnp::discover_services(found.location.clone()).await else { continue };
            let control = root
                .devices
                .iter()
                .flat_map(|d| d.iter_services(tracing::Span::none()))
                .find(|(_, s)| s.service_type == FIREWALL_V6)
                .and_then(|(_, s)| found.location.join(&s.control_url).ok())
                // Only the router that described itself, not an address it names.
                .filter(|c| c.host() == found.location.host());
            let Some(control) = control else { continue };
            let host: Option<IpAddr> = control.host_str().and_then(|h| h.parse().ok());
            let (Some(host), Some(port)) = (host, control.port_or_known_default()) else { continue };
            let v6 = SocketAddr::V6(outside.gateway(port));
            return Some(Igd { control, v4: SocketAddr::new(host, port), v6 });
        }
        None
    }
    .boxed()
}

/// Keep `ports` open through the router's IPv6 firewall service until
/// `stopped`, then close them. Its pinholes are leased like the PCP mappings
/// and renewed (UpdatePinhole) every half lease; one the router has
/// forgotten - it restarted - is asked for again.
async fn keep_pinholes(outside: Outside6, find: &Finder, ports: &[(Proto, u16)], stopped: Stopped) {
    let client = outside.client;
    let mut ids: Vec<Option<String>> = vec![None; ports.len()];
    let mut failing = vec![false; ports.len()];
    let mut igd: Option<Igd> = None;
    let mut said_none = false;

    loop {
        let round = async {
            if igd.is_none() {
                igd = find(outside).await;
                match &igd {
                    Some(found) => {
                        let wanted: Vec<String> = ports.iter().map(|(p, n)| format!("{} {n}", p.name())).collect();
                        tracing::info!(
                            "port mapping: asking the UPnP router at {} to open {} to {client} (IPv6)",
                            found.v4,
                            wanted.join(", ")
                        );
                    }
                    None if !said_none => {
                        said_none = true;
                        tracing::info!(
                            "port mapping: no UPnP router offers to open its IPv6 firewall; looking again every 5 minutes"
                        );
                    }
                    None => {}
                }
            }
            let Some(found) = &igd else { return false };
            let mut any = false;
            for ((id, failed), &(proto, port)) in ids.iter_mut().zip(&mut failing).zip(ports) {
                let renewed = match id.as_deref() {
                    Some(old) => {
                        let args = format!("<UniqueID>{old}</UniqueID><NewLeaseTime>{LIFETIME}</NewLeaseTime>");
                        found.ask("UpdatePinhole", &args, client).await.ok().map(|_| old.to_owned())
                    }
                    None => None,
                };
                let now = match renewed {
                    Some(old) => Ok(old),
                    None => {
                        let args = format!(
                            "<RemoteHost></RemoteHost><RemotePort>0</RemotePort>\
                             <InternalClient>{client}</InternalClient><InternalPort>{port}</InternalPort>\
                             <Protocol>{}</Protocol><LeaseTime>{LIFETIME}</LeaseTime>",
                            proto.ip_protocol()
                        );
                        found.ask("AddPinhole", &args, client).await.and_then(|reply| {
                            xml_field(&reply, "UniqueID").ok_or_else(|| "no UniqueID in the answer".to_owned())
                        })
                    }
                };
                match now {
                    Ok(new) => {
                        if id.is_none() {
                            tracing::info!("UPnP (IPv6): the router lets {} {port} in", proto.name());
                        }
                        *id = Some(new);
                        *failed = false;
                        any = true;
                    }
                    Err(why) => {
                        if id.take().is_some() || !*failed {
                            tracing::warn!("UPnP (IPv6): the router did not open {} {port}: {why}", proto.name());
                        }
                        *failed = true;
                    }
                }
            }
            any
        };
        let any = tokio::select! {
            any = round => any,
            _ = stopped.clone() => break,
        };
        if !any {
            igd = None; // look again next time: the router may be another one by then
        }
        let pause = if any { Duration::from_secs(u64::from(LIFETIME / 2)) } else { QUIET };
        tokio::select! {
            _ = stopped.clone() => break,
            _ = tokio::time::sleep(pause) => {}
        }
    }

    // Best effort, like the PCP deletes: a pinhole whose answer a stop cut
    // off is not known here, and closes when its lease runs out.
    if let Some(found) = &igd {
        for id in ids.iter().flatten() {
            let _ = found.ask("DeletePinhole", &format!("<UniqueID>{id}</UniqueID>"), client).await;
        }
    }
}

/// One SOAP call to the IPv6 firewall service at `to`, from `from` if given:
/// the reply's text on success, why not otherwise. Plain HTTP/1.1 over a
/// socket rather than an HTTP client, because the request has to leave from a
/// chosen address and may go to a link-local one, which a URL cannot hold.
async fn soap(to: SocketAddr, from: Option<IpAddr>, control: &url::Url, action: &str, args: &str) -> Result<String, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body = format!(
        "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <u:{action} xmlns:u=\"{FIREWALL_V6}\">{args}</u:{action}></s:Body></s:Envelope>"
    );
    let path = match control.query() {
        Some(query) => format!("{}?{query}", control.path()),
        None => control.path().to_owned(),
    };
    let host = match to {
        SocketAddr::V6(a) => format!("[{}]:{}", a.ip(), a.port()),
        SocketAddr::V4(a) => a.to_string(),
    };
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: text/xml; charset=\"utf-8\"\r\n\
         SOAPAction: \"{FIREWALL_V6}#{action}\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let talk = async {
        let sock = if to.is_ipv6() { tokio::net::TcpSocket::new_v6()? } else { tokio::net::TcpSocket::new_v4()? };
        if let Some(from) = from {
            sock.bind(SocketAddr::new(from, 0))?;
        }
        let mut stream = sock.connect(to).await?;
        stream.write_all(request.as_bytes()).await?;
        let mut reply = Vec::new();
        stream.take(64 * 1024).read_to_end(&mut reply).await?;
        Ok::<_, std::io::Error>(reply)
    };
    let reply = match tokio::time::timeout(Duration::from_secs(5), talk).await {
        Ok(Ok(reply)) => reply,
        Ok(Err(e)) => return Err(format!("{to}: {e}")),
        Err(_) => return Err(format!("{to}: no answer")),
    };
    let reply = String::from_utf8_lossy(&reply).into_owned();
    if reply.split_whitespace().nth(1) == Some("200") {
        return Ok(reply);
    }
    Err(match (xml_field(&reply, "errorCode"), xml_field(&reply, "errorDescription")) {
        (Some(code), Some(text)) => format!("{to}: UPnP error {code} ({text})"),
        (Some(code), None) => format!("{to}: UPnP error {code}"),
        _ => format!("{to}: HTTP {}", reply.split_whitespace().nth(1).unwrap_or("without a status")),
    })
}

/// The text of the first `<name>` element: enough for a SOAP reply's few
/// plain fields.
fn xml_field(text: &str, name: &str) -> Option<String> {
    let start = text.find(&format!("<{name}>"))? + name.len() + 2;
    let len = text[start..].find('<')?;
    Some(text[start..start + len].trim().to_owned())
}

/// One request for `m`, in whichever protocol the router speaks.
async fn map(router: &Router, pcp: &mut bool, m: &Mapping, lifetime: u32) -> Option<Answer> {
    if *pcp {
        let request = pcp_request(m.proto, m.port, lifetime, router.client, m.nonce);
        match ask(&router.sock, &request, |b| read_pcp(b, m.proto, m.port, m.nonce)).await {
            Some(Answer::OldRouter) | None if router.natpmp => *pcp = false,
            Some(Answer::OldRouter) => return None,
            answer => return answer,
        }
    }
    let request = natpmp_request(m.proto, m.port, lifetime);
    let answer = ask(&router.sock, &request, |b| read_natpmp(b, m.proto, m.port)).await;
    if answer.is_none() {
        // Nobody spoke NAT-PMP either: try PCP again next time.
        *pcp = true;
    }
    answer
}

/// The IPv4 default gateway, which is where both protocols' server lives.
fn gateway_v4() -> Option<Ipv4Addr> {
    #[cfg(target_os = "linux")]
    {
        linux_gateway(&std::fs::read_to_string("/proc/net/route").ok()?)
    }
    #[cfg(target_os = "macos")]
    {
        macos_gateway(&route_get(&["-n", "get", "default"])?)?.0.parse().ok()
    }
    #[cfg(windows)]
    {
        use winapi::shared::ipmib::MIB_IPFORWARDROW;
        use winapi::um::iphlpapi::GetBestRoute;
        // The route to a public address is the default route. 1.1.1.1 reads
        // the same in either byte order.
        let mut row: MIB_IPFORWARDROW = unsafe { std::mem::zeroed() };
        // SAFETY: `row` is a valid, writable MIB_IPFORWARDROW.
        if unsafe { GetBestRoute(0x0101_0101, 0, &mut row) } != 0 {
            return None;
        }
        let hop = Ipv4Addr::from(row.dwForwardNextHop.to_ne_bytes());
        (!hop.is_unspecified()).then_some(hop)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        None
    }
}

/// The IPv6 default router, and the index of the interface it is on - which
/// a link-local address (the usual kind for a router) is useless without.
fn gateway_v6() -> Option<(Ipv6Addr, u32)> {
    #[cfg(target_os = "linux")]
    {
        let (gw, dev) = linux_gateway_v6(&std::fs::read_to_string("/proc/net/ipv6_route").ok()?)?;
        Some((gw, interface_index(&dev)))
    }
    #[cfg(target_os = "macos")]
    {
        let (gw, dev) = macos_gateway(&route_get(&["-n", "get", "-inet6", "default"])?)?;
        // "fe80::1%en0": the zone is the interface, named again on its own line.
        let gw = gw.split('%').next()?.parse().ok()?;
        Some((gw, dev.map(|d| interface_index(&d)).unwrap_or(0)))
    }
    #[cfg(windows)]
    {
        use winapi::shared::netioapi::{GetBestRoute2, MIB_IPFORWARD_ROW2};
        use winapi::shared::ws2def::AF_INET6;
        use winapi::shared::ws2ipdef::SOCKADDR_INET;
        // SAFETY: plain-data structures, zeroed and then filled in by the
        // call; the union is read as IPv6 only after the family says so.
        unsafe {
            let mut dest: SOCKADDR_INET = std::mem::zeroed();
            *dest.si_family_mut() = AF_INET6 as u16;
            *dest.Ipv6_mut().sin6_addr.u.Byte_mut() = OUTSIDE_V6.octets();
            let mut row: MIB_IPFORWARD_ROW2 = std::mem::zeroed();
            let mut source: SOCKADDR_INET = std::mem::zeroed();
            if GetBestRoute2(std::ptr::null_mut(), 0, std::ptr::null(), &dest, 0, &mut row, &mut source) != 0
                || *row.NextHop.si_family() != AF_INET6 as u16
            {
                return None;
            }
            let hop = Ipv6Addr::from(*row.NextHop.Ipv6().sin6_addr.u.Byte());
            (!hop.is_unspecified()).then_some((hop, row.InterfaceIndex))
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        None
    }
}

#[cfg(unix)]
fn interface_index(name: &str) -> u32 {
    use network_interface::{NetworkInterface, NetworkInterfaceConfig};
    NetworkInterface::show()
        .ok()
        .and_then(|all| all.into_iter().find(|i| i.name == name))
        .map_or(0, |i| i.index)
}

#[cfg(target_os = "macos")]
fn route_get(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("/sbin/route").args(args).output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `route -n get` output: the gateway, and the interface if it says.
#[cfg(any(target_os = "macos", test))]
fn macos_gateway(out: &str) -> Option<(String, Option<String>)> {
    let field = |name: &str| {
        out.lines().find_map(|l| l.trim().strip_prefix(name).map(|v| v.trim().to_owned()))
    };
    Some((field("gateway:")?, field("interface:")))
}

/// The default route's gateway from `/proc/net/route`, whose addresses are the
/// kernel's network-order words printed as host integers.
#[cfg(any(target_os = "linux", test))]
fn linux_gateway(table: &str) -> Option<Ipv4Addr> {
    const RTF_GATEWAY: u32 = 0x2;
    table.lines().skip(1).find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        let flags = u32::from_str_radix(f.get(3)?, 16).ok()?;
        if *f.get(1)? != "00000000" || flags & RTF_GATEWAY == 0 {
            return None;
        }
        let gw = u32::from_str_radix(f.get(2)?, 16).ok()?;
        Some(Ipv4Addr::from(gw.to_ne_bytes()))
    })
}

/// The default route with the lowest metric from `/proc/net/ipv6_route`:
/// destination, prefix length, source, its length, next hop, metric, use
/// and reference counts, flags, device - addresses as 32 hex digits.
#[cfg(any(target_os = "linux", test))]
fn linux_gateway_v6(table: &str) -> Option<(Ipv6Addr, String)> {
    const RTF_GATEWAY: u32 = 0x2;
    let hex = |s: &str| u128::from_str_radix(s, 16).ok().map(Ipv6Addr::from);
    table
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            let (dest, len, hop) = (hex(f.first()?)?, f.get(1)?, hex(f.get(4)?)?);
            let metric = u32::from_str_radix(f.get(5)?, 16).ok()?;
            let flags = u32::from_str_radix(f.get(8)?, 16).ok()?;
            let dev = f.get(9)?.to_string();
            (dest.is_unspecified() && *len == "00" && !hop.is_unspecified() && flags & RTF_GATEWAY != 0)
                .then_some((metric, hop, dev))
        })
        .min_by_key(|(metric, ..)| *metric)
        .map(|(_, hop, dev)| (hop, dev))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_laid_out_as_the_rfcs_say() {
        let n = *b"nonce-123456";
        let p = pcp_request(Proto::Udp, 6881, 120, Ipv4Addr::new(10, 0, 0, 5).into(), n);
        assert_eq!(&p[..8], &[2, 1, 0, 0, 0, 0, 0, 120]);
        assert_eq!(&p[8..24], &Ipv4Addr::new(10, 0, 0, 5).to_ipv6_mapped().octets());
        assert_eq!(&p[24..36], &n);
        assert_eq!(p[36], 17);
        assert_eq!(&p[40..44], &[0x1a, 0xe1, 0x1a, 0xe1]);
        assert_eq!(&p[44..60], &Ipv4Addr::UNSPECIFIED.to_ipv6_mapped().octets());

        // IPv6: the address itself, and "any" IPv6 address outside.
        let v6: Ipv6Addr = "2001:db8::5".parse().unwrap();
        let p = pcp_request(Proto::Tcp, 6881, 120, v6.into(), n);
        assert_eq!(&p[8..24], &v6.octets());
        assert_eq!(p[36], 6);
        assert_eq!(&p[44..60], &[0; 16]);

        let q = natpmp_request(Proto::Tcp, 6881, 0);
        assert_eq!(q, [0, 2, 0, 0, 0x1a, 0xe1, 0x1a, 0xe1, 0, 0, 0, 0]);
    }

    #[test]
    fn answers_are_read_and_strays_ignored() {
        let n = *b"nonce-123456";
        let mut a = pcp_answer(&pcp_request(Proto::Tcp, 6881, 120, Ipv4Addr::LOCALHOST.into(), n));
        assert_eq!(read_pcp(&a, Proto::Tcp, 6881, n), Some(Answer::Mapped { external: 6881, lifetime: 120 }));
        assert_eq!(read_pcp(&a, Proto::Udp, 6881, n), None, "another protocol's answer");
        assert_eq!(read_pcp(&a, Proto::Tcp, 6881, *b"other-nonce!"), None, "another request's answer");
        a[3] = 2; // NOT_AUTHORIZED
        assert_eq!(read_pcp(&a, Proto::Tcp, 6881, n), Some(Answer::Refused(2)));
        // What a NAT-PMP-only router sends back to a PCP request.
        assert_eq!(read_pcp(&[0, 0x81, 0, 1, 0, 0, 0, 9], Proto::Tcp, 6881, n), Some(Answer::OldRouter));

        let mut b = [0u8; 16];
        b[1] = 130;
        b[8..10].copy_from_slice(&6881u16.to_be_bytes());
        b[10..12].copy_from_slice(&40000u16.to_be_bytes());
        b[12..16].copy_from_slice(&60u32.to_be_bytes());
        assert_eq!(read_natpmp(&b, Proto::Tcp, 6881), Some(Answer::Mapped { external: 40000, lifetime: 60 }));
        assert_eq!(read_natpmp(&b, Proto::Udp, 6881), None);
        b[3] = 3;
        assert_eq!(read_natpmp(&b, Proto::Tcp, 6881), Some(Answer::Refused(3)));
    }

    #[test]
    fn the_default_gateways_are_found() {
        let table = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                     eth0\t0001A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0\n\
                     eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n";
        let expect = if cfg!(target_endian = "little") { Ipv4Addr::new(192, 168, 1, 1) } else { Ipv4Addr::new(1, 1, 168, 192) };
        assert_eq!(linux_gateway(table), Some(expect));
        assert_eq!(linux_gateway("Iface\tDestination\tGateway\tFlags\n"), None, "no default route");

        // Two default routes (wired and wireless) and the loopback's reject
        // route, whose next hop is all zeros: the lower metric wins.
        let zero = "00000000000000000000000000000000";
        let v6 = format!(
            "{zero} 00 {zero} 00 fe800000000000000000000000000001 00000258 00000001 00000000 00000003 wlan0\n\
             {zero} 00 {zero} 00 fe800000000000000000000000000002 00000064 00000001 00000000 00000003 eth0\n\
             {zero} 00 {zero} 00 {zero} ffffffff 00000001 00000000 00200200 lo\n\
             20010db8000000000000000000000000 40 {zero} 00 {zero} 00000100 00000001 00000000 00000001 eth0\n"
        );
        assert_eq!(linux_gateway_v6(&v6), Some(("fe80::2".parse().unwrap(), "eth0".to_owned())));
        assert_eq!(linux_gateway_v6(&format!("{zero} 00 {zero} 00 {zero} ffffffff 1 0 00200200 lo\n")), None);

        let mac = "   route to: default\ndestination: default\n       mask: default\n    gateway: fe80::1%en0\n  interface: en0\n";
        assert_eq!(macos_gateway(mac), Some(("fe80::1%en0".to_owned(), Some("en0".to_owned()))));
        assert_eq!(macos_gateway("route: writing to routing socket: not in table\n"), None);
    }

    /// A PCP server's success answer to `request`: the same nonce and
    /// ports, the asked-for lifetime.
    fn pcp_answer(request: &[u8]) -> Vec<u8> {
        let mut a = vec![0u8; 60];
        a[0] = 2;
        a[1] = 0x81;
        a[4..8].copy_from_slice(&request[4..8]);
        a[24..60].copy_from_slice(&request[24..60]);
        a
    }

    /// A router on loopback that answers like `answer` and logs every request
    /// as (version, lifetime, nonce or port).
    async fn mock(bind: &str, answer: fn(&[u8]) -> Vec<u8>) -> (SocketAddr, Arc<std::sync::Mutex<Vec<(u8, u32, Vec<u8>)>>>) {
        let server = UdpSocket::bind(bind).await.unwrap();
        let addr = server.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 1100];
            loop {
                let (n, from) = server.recv_from(&mut buf).await.unwrap();
                let r = &buf[..n];
                let entry = if r[0] == 2 {
                    (2, u32::from_be_bytes([r[4], r[5], r[6], r[7]]), r[24..36].to_vec())
                } else {
                    (0, u32::from_be_bytes([r[8], r[9], r[10], r[11]]), r[4..6].to_vec())
                };
                log.lock().unwrap().push(entry);
                server.send_to(&answer(r), from).await.unwrap();
            }
        });
        (addr, seen)
    }

    async fn router_to(gateway: SocketAddr) -> Router {
        let sock = UdpSocket::bind(SocketAddr::new(gateway.ip(), 0)).await.unwrap();
        sock.connect(gateway).await.unwrap();
        Router { client: gateway.ip(), sock, gateway, natpmp: gateway.is_ipv4() }
    }

    /// A SOAP server on loopback for the IPv6 firewall service: logs each
    /// call (action, the address it came from, body) and answers AddPinhole
    /// with a new UniqueID - or, refusing, every call with miniupnpd's 606.
    async fn soap_mock(bind: &str, refuse: bool) -> (SocketAddr, Arc<std::sync::Mutex<Vec<(String, IpAddr, String)>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let server = tokio::net::TcpListener::bind(bind).await.unwrap();
        let addr = server.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let mut next = 0;
            loop {
                let (mut conn, from) = server.accept().await.unwrap();
                let mut got = Vec::new();
                let mut buf = [0u8; 4096];
                // Headers, then Content-Length's worth of body.
                let request = loop {
                    let n = conn.read(&mut buf).await.unwrap();
                    got.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&got).into_owned();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let len: usize = text
                            .lines()
                            .find_map(|l| l.strip_prefix("Content-Length: "))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap();
                        if got.len() >= end + 4 + len {
                            break text;
                        }
                    }
                    assert!(n > 0, "the request ended early");
                };
                let action = request
                    .lines()
                    .find_map(|l| l.strip_prefix("SOAPAction: "))
                    .and_then(|v| v.trim_matches('"').rsplit('#').next())
                    .unwrap()
                    .to_owned();
                assert!(request.contains(&format!("\"{FIREWALL_V6}#{action}\"")), "{request}");
                log.lock().unwrap().push((action.clone(), from.ip(), request.clone()));
                let reply = if refuse {
                    let body = "<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>606</errorCode>\
                                <errorDescription>Action not authorized</errorDescription></UPnPError>\
                                </detail></s:Fault></s:Body></s:Envelope>";
                    format!("HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\n\r\n{body}", body.len())
                } else {
                    next += 1;
                    let out = if action == "AddPinhole" { format!("<UniqueID>{next}</UniqueID>") } else { String::new() };
                    let body = format!("<s:Envelope><s:Body><u:{action}Response>{out}</u:{action}Response></s:Body></s:Envelope>");
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len())
                };
                conn.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        (addr, seen)
    }

    /// UPnP's IPv6 firewall: a pinhole per port, asked for over IPv6 from the
    /// address being opened, deleted by the ID the router gave on stop; and
    /// a router that turns IPv6 requests down is asked over IPv4 instead.
    #[test]
    fn upnp_opens_the_ipv6_firewall_and_closes_it_on_stop() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let outside = Outside6 { client: Ipv6Addr::LOCALHOST, router: Ipv6Addr::LOCALHOST, scope: 0 };
            let ports = [(Proto::Tcp, 6881), (Proto::Udp, 6882)];
            for v6_refuses in [false, true] {
                let (v6, over_v6) = soap_mock("[::1]:0", v6_refuses).await;
                let (v4, over_v4) = soap_mock("127.0.0.1:0", false).await;
                let control: url::Url = format!("http://{v4}/ctl/IPv6FC").parse().unwrap();
                let find: Finder = Box::new(move |_| {
                    let control = control.clone();
                    async move { Some(Igd { control, v4, v6 }) }.boxed()
                });
                let (stop, stopped) = stopper();
                let task = tokio::spawn(async move { keep_pinholes(outside, &find, &ports, stopped).await });
                let served = if v6_refuses { &over_v4 } else { &over_v6 };
                let adds = || served.lock().unwrap().iter().filter(|c| c.0 == "AddPinhole").count();
                for _ in 0..100 {
                    if adds() == 2 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                assert_eq!(adds(), 2, "refusing over IPv6: {v6_refuses}");
                let _ = stop.send(());
                task.await.unwrap();

                let calls = served.lock().unwrap().clone();
                for (call, (proto, port)) in calls.iter().filter(|c| c.0 == "AddPinhole").zip(ports) {
                    assert!(call.2.contains(&format!("<InternalClient>::1</InternalClient><InternalPort>{port}</InternalPort>")));
                    assert!(call.2.contains(&format!("<Protocol>{}</Protocol><LeaseTime>120</LeaseTime>", proto.ip_protocol())));
                    assert!(call.2.contains("<RemoteHost></RemoteHost><RemotePort>0</RemotePort>"));
                    assert!(call.2.contains("POST /ctl/IPv6FC HTTP/1.1"));
                }
                let deleted: Vec<&str> = calls
                    .iter()
                    .filter(|c| c.0 == "DeletePinhole")
                    .filter_map(|c| c.2.split("<UniqueID>").nth(1)?.split('<').next())
                    .collect();
                assert_eq!(deleted, ["1", "2"], "each pinhole deleted by its own ID");
                if v6_refuses {
                    // Asked over IPv6 first every time, and turned down.
                    assert!(over_v6.lock().unwrap().iter().filter(|c| c.0 == "AddPinhole").count() >= 2);
                } else {
                    assert!(calls.iter().all(|c| c.1 == IpAddr::V6(Ipv6Addr::LOCALHOST)), "from the opened address");
                    assert!(over_v4.lock().unwrap().is_empty(), "IPv4 only when IPv6 fails");
                }
            }
        });
    }

    fn stopper() -> (tokio::sync::oneshot::Sender<()>, Stopped) {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        (tx, async move { let _ = rx.await; }.boxed().shared())
    }

    /// The whole exchange against a NAT-PMP-only server on loopback: the PCP
    /// request is turned down in NAT-PMP's format, the mapping is made in
    /// NAT-PMP, and stopping deletes it.
    #[test]
    fn falls_back_to_natpmp_and_deletes_on_stop() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let (gateway, seen) = mock("127.0.0.1:0", |r| {
                if r[0] == 2 {
                    return vec![0, 0x81, 0, 1, 0, 0, 0, 7]; // unsupported version
                }
                let mut a = vec![0, 128 + r[1], 0, 0, 0, 0, 0, 7];
                a.extend_from_slice(&r[4..12]);
                a
            })
            .await;
            let router = router_to(gateway).await;
            let mut pcp = true;
            let m = Mapping { proto: Proto::Tcp, port: 6881, nonce: [7; 12], last: None };
            let got = map(&router, &mut pcp, &m, LIFETIME).await;
            assert_eq!(got, Some(Answer::Mapped { external: 6881, lifetime: LIFETIME }));
            assert!(!pcp, "a NAT-PMP-only router is then asked in NAT-PMP");
            map(&router, &mut pcp, &m, 0).await;
            let port = 6881u16.to_be_bytes().to_vec();
            let got: Vec<_> = seen.lock().unwrap().iter().filter(|e| e.0 == 0).cloned().collect();
            assert_eq!(got, vec![(0, LIFETIME, port.clone()), (0, 0, port)]);
        });
    }

    /// PCP over IPv6 maps the client's own address, and a router that only
    /// knows NAT-PMP is not asked in it there - NAT-PMP has no IPv6 form.
    #[test]
    fn ipv6_is_pcp_only() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let Ok(_) = std::net::UdpSocket::bind("[::1]:0") else {
                eprintln!("no IPv6 loopback here; skipped");
                return;
            };
            let (gateway, seen) = mock("[::1]:0", pcp_answer).await;
            let router = router_to(gateway).await;
            let (mut pcp, m) = (true, Mapping { proto: Proto::Udp, port: 51413, nonce: [9; 12], last: None });
            assert_eq!(map(&router, &mut pcp, &m, LIFETIME).await, Some(Answer::Mapped { external: 51413, lifetime: LIFETIME }));

            assert_eq!(seen.lock().unwrap()[0].0, 2);

            let (old, asked) = mock("[::1]:0", |_| vec![0, 0x81, 0, 1, 0, 0, 0, 7]).await;
            let router = router_to(old).await;
            assert_eq!(map(&router, &mut pcp, &m, LIFETIME).await, None);
            assert!(pcp, "still PCP: there is nothing else to ask in");
            assert!(asked.lock().unwrap().iter().all(|e| e.0 == 2), "asked an IPv6 router in NAT-PMP");
        });
    }

    /// The fix for a settings change: the next session's runner sends nothing
    /// until the stopping one has deleted its mappings, so the delete cannot
    /// land after - and undo - the new mapping.
    #[test]
    fn a_new_runner_waits_for_the_old_ones_deletes() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let (gateway, seen) = mock("127.0.0.1:0", pcp_answer).await;
            let turn = Arc::new(tokio::sync::Mutex::new(()));
            let ports = vec![(Proto::Tcp, 6881), (Proto::Udp, 6881)];
            let wait_for = |n: usize| {
                let seen = seen.clone();
                async move {
                    while seen.lock().unwrap().len() < n {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
            };

            let (stop_old, stopped) = stopper();
            let old = tokio::spawn(serve(vec![router_to(gateway).await], None, ports.clone(), stopped, turn.clone()));
            wait_for(2).await; // both mapped
            let (stop_new, stopped) = stopper();
            let new = tokio::spawn(serve(vec![router_to(gateway).await], None, ports, stopped, turn.clone()));
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(seen.lock().unwrap().len(), 2, "the new runner asked while the old one held its mappings");
            stop_old.send(()).unwrap();
            old.await.unwrap();
            wait_for(6).await; // the old one's two deletes, the new one's two maps
            stop_new.send(()).unwrap();
            new.await.unwrap();

            let lifetimes: Vec<u32> = seen.lock().unwrap().iter().map(|e| e.1).collect();
            assert_eq!(lifetimes, [LIFETIME, LIFETIME, 0, 0, LIFETIME, LIFETIME, 0, 0]);
        });
    }

    /// What a host on the LAN sends back when it answers a UPnP search is
    /// untrusted (vendor patch 0042): a description nested 2,000 deep used to
    /// overflow the stack and abort the client, and one of any size was read
    /// whole. Both are refused now, and an answer may only point at itself.
    #[test]
    fn a_hostile_upnp_answer_is_refused_not_obeyed() {
        use librqbit_upnp::{discover_services, parse_upnp_discover_response};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let answer = |location: &str| format!("HTTP/1.1 200 OK\r\nLOCATION: {location}\r\n\r\n");
        let from: SocketAddr = "192.168.1.1:1900".parse().unwrap();
        let mapped: SocketAddr = "[::ffff:192.168.1.1]:1900".parse().unwrap();
        assert!(parse_upnp_discover_response(answer("http://192.168.1.1:5000/d.xml").as_bytes(), from).is_ok());
        assert!(parse_upnp_discover_response(answer("http://192.168.1.1:5000/d.xml").as_bytes(), mapped).is_ok());
        for elsewhere in ["http://10.9.9.9:5000/d.xml", "http://intranet.example/d.xml"] {
            assert!(parse_upnp_discover_response(answer(elsewhere).as_bytes(), from).is_err(), "{elsewhere}");
        }

        let deep = format!("<root>{}</root>", "<device><deviceList>".repeat(1000));
        let big = format!("<root><x>{}</x></root>", "a".repeat(200_000));
        let ok = "<root><device><deviceType>t</deviceType><friendlyName>f</friendlyName></device></root>";
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            for (body, refused) in [(deep, true), (big, true), (ok.to_owned(), false)] {
                let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let at = server.local_addr().unwrap();
                let serve = async move {
                    let (mut conn, _) = server.accept().await.unwrap();
                    let mut buf = [0u8; 1024];
                    let _ = conn.read(&mut buf).await;
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = conn.write_all(head.as_bytes()).await;
                    let _ = conn.write_all(body.as_bytes()).await;
                };
                let (got, ()) = tokio::join!(discover_services(format!("http://{at}/d.xml").parse().unwrap()), serve);
                assert_eq!(got.is_err(), refused, "{got:?}");
            }
        });
    }
}
