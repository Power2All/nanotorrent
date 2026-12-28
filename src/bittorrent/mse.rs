//! MSE / PE (Message Stream Encryption) for peer connections, injected through
//! the librqbit stream seams (see vendor/librqbit/PATCHES.md, patch 0002).
//!
//! - Outgoing: the `StreamTransform` seam runs the *initiator* handshake
//!   (`MseTransform`).
//! - Incoming: the `IncomingStreamTransform` seam (accept path) runs the
//!   *responder* handshake (`IncomingMseTransform`), first peeking whether the
//!   peer is speaking plaintext BitTorrent or MSE.
//!
//! Both wrap the peer socket in RC4 once negotiated.
//!
//! Mode: RC4 is **required** for encrypted connections. Outgoing we advertise
//! only RC4 in `crypto_provide`; incoming we insist the peer offered RC4. A
//! peer that will not do RC4 is dropped - that is the point of a "require
//! encryption" setting.

use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};

use anyhow::{bail, Context as _, Result};
use librqbit::{BoxAsyncRead, BoxAsyncWrite, Id20, IncomingStreamTransform, StreamTransform};
use num_bigint::BigUint;
use librqbit_sha1_wrapper::{ISha1, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

/// The 768-bit MSE Diffie-Hellman prime (`P`), generator `G = 2`. This is the
/// fixed prime from the MSE spec, shared by every client that speaks it.
const P_HEX: &str = "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD1\
29024E088A67CC74020BBEA63B139B22514A08798E3404DD\
EF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245\
E485B576625E7EC6F44C42E9A63A36210000000000090563";

const DH_LEN: usize = 96; // 768 bits
const VC: [u8; 8] = [0u8; 8]; // verification constant
const CRYPTO_RC4: [u8; 4] = [0, 0, 0, 2]; // crypto_provide / crypto_select bit for RC4
const MAX_PAD: usize = 512;

/// The 768-bit prime MSE fixes for its Diffie-Hellman exchange (BEP 8 / the
/// MSE spec). Not a choice - both ends must use this exact value.
fn dh_prime() -> BigUint {
    // `P_HEX` is a compile-time literal, so this cannot fail on input.
    BigUint::parse_bytes(P_HEX.as_bytes(), 16).expect("P_HEX is hex")
}

/// Left-pad a big-endian number to exactly `DH_LEN` bytes.
fn to_dh_bytes(n: &BigUint) -> [u8; DH_LEN] {
    let b = n.to_bytes_be();
    let mut out = [0u8; DH_LEN];
    let start = DH_LEN - b.len().min(DH_LEN);
    out[start..].copy_from_slice(&b[b.len().saturating_sub(DH_LEN)..]);
    out
}

/// A fresh DH keypair: private key X (160 random bits), public Y = G^X mod P.
fn dh_keypair() -> (BigUint, [u8; DH_LEN]) {
    let mut x = [0u8; 20];
    rand::fill(&mut x[..]);
    let x = BigUint::from_bytes_be(&x);
    let y = to_dh_bytes(&BigUint::from(2u32).modpow(&x, &dh_prime()));
    (x, y)
}

/// SHA1 over the concatenation of `parts`.
pub(crate) fn sha1(parts: &[&[u8]]) -> [u8; 20] {
    let mut h = Sha1::new();
    for p in parts {
        h.update(p);
    }
    h.finish()
}

/// RC4 stream cipher. Encryption and decryption are the same XOR operation.
struct Rc4 {
    s: [u8; 256],
    i: u8,
    j: u8,
}

impl Rc4 {
    /// Key-scheduling algorithm: shuffle the 256-byte state with the key.
    fn new(key: &[u8]) -> Self {
        let mut s = [0u8; 256];
        for (k, slot) in s.iter_mut().enumerate() {
            *slot = k as u8;
        }
        let mut j = 0u8;
        for k in 0..256 {
            j = j
                .wrapping_add(s[k])
                .wrapping_add(key[k % key.len()]);
            s.swap(k, j as usize);
        }
        Rc4 { s, i: 0, j: 0 }
    }

    /// The MSE stream cipher for one direction: keyed with
    /// HASH(`label`, S, SKEY), first 1024 keystream bytes discarded.
    fn keyed(label: &[u8], s: &[u8], skey: &[u8]) -> Self {
        let mut rc4 = Rc4::new(&sha1(&[label, s, skey]));
        rc4.discard(1024);
        rc4
    }

    /// One byte of keystream (the pseudo-random generation algorithm).
    #[inline]
    fn next_byte(&mut self) -> u8 {
        self.i = self.i.wrapping_add(1);
        self.j = self.j.wrapping_add(self.s[self.i as usize]);
        self.s.swap(self.i as usize, self.j as usize);
        let t = self.s[self.i as usize].wrapping_add(self.s[self.j as usize]);
        self.s[t as usize]
    }

    /// XOR `data` in place with the keystream.
    fn apply(&mut self, data: &mut [u8]) {
        for b in data.iter_mut() {
            *b ^= self.next_byte();
        }
    }

    /// Discard `n` keystream bytes (MSE requires discarding the first 1024).
    fn discard(&mut self, n: usize) {
        for _ in 0..n {
            self.next_byte();
        }
    }
}

/// Perform the MSE initiator handshake over the raw stream halves. On success
/// returns `(encrypt, decrypt)` RC4 ciphers positioned at the start of the
/// payload (i.e. ready for the BitTorrent handshake).
async fn client_handshake<R, W>(
    read: &mut R,
    write: &mut W,
    info_hash: [u8; 20],
) -> Result<(Rc4, Rc4)>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    // Private key Xa, public Ya.
    let (xa, ya) = dh_keypair();

    // Step 1: send Ya (no padding).
    write.write_all(&ya).await.context("sending DH public key")?;
    write.flush().await.ok();

    // Step 2: receive Yb (exactly 96 bytes; PadB, if any, follows and is
    // consumed during VC resynchronisation below).
    let mut yb = [0u8; DH_LEN];
    read.read_exact(&mut yb)
        .await
        .context("reading peer DH public key")?;
    let s = to_dh_bytes(&BigUint::from_bytes_be(&yb).modpow(&xa, &dh_prime()));

    // Key derivation.
    let req1 = sha1(&[b"req1", &s]);
    let req2 = sha1(&[b"req2", &info_hash]);
    let req3 = sha1(&[b"req3", &s]);
    let req2_3: [u8; 20] = std::array::from_fn(|i| req2[i] ^ req3[i]);
    let mut enc = Rc4::keyed(b"keyA", &s, &info_hash);
    let mut dec = Rc4::keyed(b"keyB", &s, &info_hash);

    // Step 3: HASH('req1',S) || (HASH('req2',SKEY) xor HASH('req3',S)) ||
    // ENCRYPT(VC || crypto_provide || len(PadC)=0 || len(IA)=0).
    let mut payload = [&VC[..], &CRYPTO_RC4, &[0, 0], &[0, 0]].concat();
    enc.apply(&mut payload);

    let out = [&req1[..], &req2_3, &payload].concat();
    write.write_all(&out).await.context("sending MSE request")?;
    write.flush().await.ok();

    // Step 4: resynchronise on the peer's encrypted VC. The peer prefixed an
    // unknown amount of PadB before this; the encrypted VC is a known 8-byte
    // pattern (keystream ^ zeros) we scan for.
    let mut enc_vc = VC;
    dec.apply(&mut enc_vc); // advances `dec` past the VC
    sync_on_pat(read, &enc_vc, MAX_PAD)
        .await
        .context("MSE VC synchronisation")?;

    // crypto_select, len(PadD), PadD - all RC4-encrypted; decrypt to keep the
    // stream in sync and to check the peer chose RC4.
    let mut sel = [0u8; 4];
    read.read_exact(&mut sel).await.context("reading crypto_select")?;
    dec.apply(&mut sel);
    if sel != CRYPTO_RC4 {
        bail!("peer did not select RC4 encryption (crypto_select={sel:?})");
    }
    read_sized(
        read,
        &mut dec,
        MAX_PAD,
        ["reading PadD length", "peer PadD too large", "reading PadD"],
    )
    .await?;

    Ok((enc, dec))
}

/// Read an encrypted `len(X) || X` field: a u16 length, then that many bytes,
/// both decrypted. Lengths over `max` are refused before anything is
/// allocated. `texts` is the error wording: reading the length, too large,
/// reading the body.
async fn read_sized<R: AsyncRead + Unpin>(
    read: &mut R,
    dec: &mut Rc4,
    max: usize,
    [len_ctx, too_large, body_ctx]: [&'static str; 3],
) -> Result<Vec<u8>> {
    let mut lp = [0u8; 2];
    read.read_exact(&mut lp).await.context(len_ctx)?;
    dec.apply(&mut lp);
    let n = u16::from_be_bytes(lp) as usize;
    if n > max {
        bail!("{too_large} ({n})");
    }
    let mut body = vec![0u8; n];
    read.read_exact(&mut body).await.context(body_ctx)?;
    dec.apply(&mut body);
    Ok(body)
}

/// Scan byte-by-byte until the last `pat.len()` bytes match `pat`, skipping up
/// to `max` bytes of preceding padding. Bounded so a peer that never sends the
/// pattern cannot make us read forever. Used by the initiator to find the
/// encrypted VC after PadB, and by the responder to skip PadA and land on the
/// `req1` hash.
async fn sync_on_pat<R: AsyncRead + Unpin>(read: &mut R, pat: &[u8], max: usize) -> Result<()> {
    let mut window: Vec<u8> = Vec::with_capacity(pat.len());
    let mut total = 0usize;
    loop {
        let mut b = [0u8; 1];
        read.read_exact(&mut b).await?;
        total += 1;
        if window.len() == pat.len() {
            window.remove(0);
        }
        window.push(b[0]);
        if window == pat {
            return Ok(());
        }
        if total > max + pat.len() {
            bail!("did not find sync pattern within padding bounds");
        }
    }
}

/// Perform the MSE responder handshake. `ya` is the peer's 96-byte DH public
/// key (already read off the wire), `candidates` are the info-hashes of our
/// active torrents - the peer's SKEY picks which one. On success returns
/// `(encrypt, decrypt, ia)` where `ia` is the already-decrypted initial
/// payload that must be replayed to the BitTorrent layer before further reads.
async fn server_handshake<R, W>(
    read: &mut R,
    write: &mut W,
    ya: [u8; DH_LEN],
    candidates: &[[u8; 20]],
) -> Result<(Rc4, Rc4, Vec<u8>)>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    // Our private key Xb, public Yb, shared secret S = Ya^Xb mod P.
    let (xb, yb) = dh_keypair();
    write.write_all(&yb).await.context("sending DH public key")?;
    write.flush().await.ok();
    let s = to_dh_bytes(&BigUint::from_bytes_be(&ya).modpow(&xb, &dh_prime()));

    // Skip PadA and land on HASH('req1', S).
    let req1 = sha1(&[b"req1", &s]);
    sync_on_pat(read, &req1, MAX_PAD)
        .await
        .context("MSE req1 synchronisation")?;

    // HASH('req2',SKEY) xor HASH('req3',S): resolve which torrent this is.
    let mut req2_3 = [0u8; 20];
    read.read_exact(&mut req2_3)
        .await
        .context("reading req2^req3")?;
    let req3 = sha1(&[b"req3", &s]);
    let target: [u8; 20] = std::array::from_fn(|i| req2_3[i] ^ req3[i]);
    let skey = candidates
        .iter()
        .find(|sk| sha1(&[b"req2", *sk]) == target)
        .copied()
        .context("no active torrent matched the incoming peer's SKEY")?;

    // The initiator encrypts with keyA, so we decrypt its stream with keyA and
    // encrypt ours with keyB.
    let mut dec = Rc4::keyed(b"keyA", &s, &skey);
    let mut enc = Rc4::keyed(b"keyB", &s, &skey);

    // ENCRYPT(VC || crypto_provide || len(PadC) || PadC || len(IA) || IA).
    let mut vc = [0u8; 8];
    read.read_exact(&mut vc).await.context("reading VC")?;
    dec.apply(&mut vc);
    if vc != VC {
        bail!("MSE VC mismatch - wrong shared secret");
    }
    let mut provide = [0u8; 4];
    read.read_exact(&mut provide)
        .await
        .context("reading crypto_provide")?;
    dec.apply(&mut provide);
    if provide[3] & 0x02 == 0 {
        bail!("incoming peer did not offer RC4 (crypto_provide={provide:?})");
    }
    read_sized(
        read,
        &mut dec,
        MAX_PAD,
        ["reading len(PadC)", "PadC too large", "reading PadC"],
    )
    .await?;
    // IA carries the peer's first payload (typically the 68-byte BitTorrent
    // handshake). Cap it so a bogus length can't force a huge allocation.
    let ia = read_sized(
        read,
        &mut dec,
        1024,
        ["reading len(IA)", "IA too large", "reading IA"],
    )
    .await?;

    // Respond: ENCRYPT(VC || crypto_select=RC4 || len(PadD)=0).
    let mut resp = [&VC[..], &CRYPTO_RC4, &[0, 0]].concat();
    enc.apply(&mut resp);
    write
        .write_all(&resp)
        .await
        .context("sending MSE response")?;
    write.flush().await.ok();

    Ok((enc, dec, ia))
}

/// A BitTorrent handshake: pstrlen, pstr, 8 reserved, info hash, peer id.
const HANDSHAKE_LEN: usize = 68;

/// Read on until `prefix` holds a whole handshake, if it holds part of one.
///
/// librqbit reads the handshake with ONE read and fails on anything shorter,
/// and a reader replaying a prefix (`Cursor::new(prefix).chain(..)`) returns
/// only the prefix on its first read. So replaying
/// the 20 bytes peeked to tell plaintext from MSE handed it 20 bytes, and every
/// plaintext incoming peer was dropped with "expected at least 48 more bytes" -
/// including another NanoTorrent with encryption off.
async fn whole_handshake<R: AsyncRead + Unpin>(mut prefix: Vec<u8>, read: &mut R) -> Result<Vec<u8>> {
    let have = prefix.len();
    if have > 0 && have < HANDSHAKE_LEN {
        prefix.resize(HANDSHAKE_LEN, 0);
        read.read_exact(&mut prefix[have..])
            .await
            .context("reading the rest of the handshake")?;
    }
    Ok(prefix)
}

/// A read half that RC4-decrypts everything it reads.
struct EncryptedRead<R> {
    inner: R,
    rc4: Rc4,
}

impl<R: AsyncRead + Unpin> AsyncRead for EncryptedRead<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let start = buf.filled().len();
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                let filled = buf.filled_mut();
                this.rc4.apply(&mut filled[start..]);
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

/// A write half that RC4-encrypts everything written. Any encrypted bytes the
/// downstream socket could not accept immediately are stashed in `pending`
/// and drained on the next write/flush/shutdown, so a caller that never calls
/// `flush` (e.g. `write_all` on a raw socket) still makes progress.
struct EncryptedWrite<W> {
    inner: W,
    rc4: Rc4,
    pending: Vec<u8>,
    pstart: usize,
}

impl<W: AsyncWrite + Unpin> EncryptedWrite<W> {
    fn new(inner: W, rc4: Rc4) -> Self {
        EncryptedWrite {
            inner,
            rc4,
            pending: Vec::new(),
            pstart: 0,
        }
    }

    fn drain(&mut self, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        while self.pstart < self.pending.len() {
            match Pin::new(&mut self.inner).poll_write(cx, &self.pending[self.pstart..]) {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(std::io::ErrorKind::WriteZero.into()));
                }
                Poll::Ready(Ok(n)) => self.pstart += n,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
        self.pending.clear();
        self.pstart = 0;
        Poll::Ready(Ok(()))
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for EncryptedWrite<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        // Flush any previously stashed ciphertext before encrypting more, so
        // the RC4 stream stays in wire order.
        std::task::ready!(this.drain(cx))?;
        let mut tmp = data.to_vec();
        this.rc4.apply(&mut tmp);
        match Pin::new(&mut this.inner).poll_write(cx, &tmp) {
            Poll::Ready(Ok(n)) => {
                if n < tmp.len() {
                    this.pending.extend_from_slice(&tmp[n..]);
                    this.pstart = 0;
                }
                Poll::Ready(Ok(data.len()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            // Socket not ready: the data is encrypted and committed to the
            // RC4 stream, so we must accept it fully and queue it.
            Poll::Pending => {
                this.pending.extend_from_slice(&tmp);
                this.pstart = 0;
                Poll::Ready(Ok(data.len()))
            }
        }
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(this.drain(cx))?;
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(this.drain(cx))?;
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

/// Requires RC4 (MSE/PE) encryption on every outgoing peer connection.
#[derive(Debug)]
pub struct MseTransform;

impl StreamTransform for MseTransform {
    fn transform(
        &self,
        _addr: SocketAddr,
        info_hash: Id20,
        mut read: BoxAsyncRead,
        mut write: BoxAsyncWrite,
    ) -> futures::future::BoxFuture<'_, Result<(BoxAsyncRead, BoxAsyncWrite)>> {
        Box::pin(async move {
            let (enc, dec) = client_handshake(&mut read, &mut write, info_hash.0).await?;
            let r: BoxAsyncRead = Box::new(EncryptedRead { inner: read, rc4: dec });
            let w: BoxAsyncWrite = Box::new(EncryptedWrite::new(write, enc));
            Ok((r, w))
        })
    }
}

/// Incoming peer connections that arrived from a public address.
///
/// The only honest evidence this client has that its listening port is
/// reachable from the internet: a peer out there opened a connection TO us and
/// got as far as the handshake. librqbit exposes no reachability signal, and
/// nothing here is going to ask a third-party "what is my IP" service about
/// it: a client that promises no telemetry does not get to make an exception
/// for its own status bar.
///
/// Counted at the accept path rather than after a successful handshake: the
/// connection arriving at all is what proves the port is open. Whether the peer
/// then speaks a protocol we like is a different question.
static INBOUND_FROM_INTERNET: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// How many peers have reached us from outside the local network.
pub fn inbound_from_internet() -> u64 {
    INBOUND_FROM_INTERNET.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether this peer is out on the internet rather than beside us.
///
/// Private, loopback, link-local, carrier-grade-NAT and unspecified addresses
/// do not count. A peer found by local service discovery connects inbound
/// without any of it crossing a router, so counting one would light up
/// "reachable" on a machine behind a firewall that blocks everything - which is
/// exactly the case this indicator exists to tell apart.
fn is_from_internet(addr: &SocketAddr) -> bool {
    match addr.ip() {
        std::net::IpAddr::V4(ip) => {
            let o = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_documentation()
                || ip.is_unspecified()
                // 100.64.0.0/10, carrier-grade NAT: the peer is inside the
                // ISP's own network, not out on the internet.
                || (o[0] == 100 && (64..128).contains(&o[1]))
                // 0.0.0.0/8 is not routable either.
                || o[0] == 0)
        }
        std::net::IpAddr::V6(ip) => {
            !(ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unique_local()
                || ip.is_unicast_link_local())
        }
    }
}

/// Accepts incoming peers that speak MSE/PE, transparently passing plaintext
/// peers through unless `require` is set (in which case plaintext is dropped).
#[derive(Debug)]
pub struct IncomingMseTransform {
    pub require: bool,
}

/// A plaintext BitTorrent handshake begins with this 20-byte prefix
/// (pstrlen=19 followed by "BitTorrent protocol"). Anything else on an
/// incoming connection is treated as an MSE DH public key.
const BT_PSTR: &[u8; 20] = b"\x13BitTorrent protocol";

/// How long an incoming peer gets to finish its handshake - plaintext or MSE.
/// The engine stops accepting once 256 incoming handshakes are pending, and
/// it waits on this transform with no deadline of its own: without one, 256
/// connections that send nothing shut every incoming peer out until restart.
const INCOMING_HANDSHAKE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(20);

impl IncomingStreamTransform for IncomingMseTransform {
    fn transform(
        &self,
        addr: SocketAddr,
        info_hashes: Vec<Id20>,
        mut read: BoxAsyncRead,
        mut write: BoxAsyncWrite,
    ) -> futures::future::BoxFuture<'_, Result<(BoxAsyncRead, BoxAsyncWrite)>> {
        // Before anything else: a peer dialled us and the connection landed
        // here, which is the whole of the evidence that the port is open.
        if is_from_internet(&addr) {
            INBOUND_FROM_INTERNET.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        let require = self.require;
        let handshake = async move {
            // Peek the first 20 bytes to tell plaintext from encrypted.
            let mut head = [0u8; 20];
            read.read_exact(&mut head)
                .await
                .context("reading incoming header")?;

            if &head == BT_PSTR {
                if require {
                    bail!("plaintext incoming peer rejected (encryption required)");
                }
                // Plaintext: replay the peeked header, otherwise untouched.
                let head = whole_handshake(head.to_vec(), &mut read).await?;
                let r: BoxAsyncRead = Box::new(std::io::Cursor::new(head).chain(read));
                return Ok((r, write));
            }

            // Encrypted: `head` is the first 20 bytes of the peer's Ya.
            let mut ya = [0u8; DH_LEN];
            ya[..20].copy_from_slice(&head);
            read.read_exact(&mut ya[20..])
                .await
                .context("reading peer DH public key")?;

            let candidates: Vec<[u8; 20]> = info_hashes.iter().map(|h| h.0).collect();
            let (enc, dec, ia) =
                server_handshake(&mut read, &mut write, ya, &candidates).await?;

            // The initial payload is usually the peer's whole handshake or
            // nothing, but MSE does not promise that.
            let mut read = EncryptedRead { inner: read, rc4: dec };
            let ia = whole_handshake(ia, &mut read).await?;
            let r: BoxAsyncRead = Box::new(std::io::Cursor::new(ia).chain(read));
            let w: BoxAsyncWrite = Box::new(EncryptedWrite::new(write, enc));
            Ok((r, w))
        };
        Box::pin(async move {
            tokio::time::timeout(INCOMING_HANDSHAKE_DEADLINE, handshake)
                .await
                .context("incoming handshake took too long")?
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // RC4 test vector from the spec: key "Key" -> keystream applied to
    // "Plaintext" yields BBF316E8D940AF0AD3.
    #[test]
    fn rc4_known_answer() {
        let mut rc4 = Rc4::new(b"Key");
        let mut data = b"Plaintext".to_vec();
        rc4.apply(&mut data);
        assert_eq!(
            data,
            [0xBB, 0xF3, 0x16, 0xE8, 0xD9, 0x40, 0xAF, 0x0A, 0xD3]
        );
    }

    #[test]
    fn sha1_known_answer() {
        // SHA1("abc") = a9993e364706816aba3e25717850c26c9cd0d89d
        assert_eq!(
            sha1(&[b"abc"]),
            [
                0xa9, 0x99, 0x3e, 0x36, 0x47, 0x06, 0x81, 0x6a, 0xba, 0x3e, 0x25, 0x71, 0x78,
                0x50, 0xc2, 0x6c, 0x9c, 0xd0, 0xd8, 0x9d
            ]
        );
    }

    // Two independent DH parties must agree on the shared secret.
    #[test]
    fn dh_shared_secret_agrees() {
        let prime = dh_prime();
        let g = BigUint::from(2u32);
        let xa = BigUint::from_bytes_be(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
        let xb = BigUint::from_bytes_be(&[10, 9, 8, 7, 6, 5, 4, 3, 2, 1]);
        let ya = g.modpow(&xa, &prime);
        let yb = g.modpow(&xb, &prime);
        let sa = to_dh_bytes(&yb.modpow(&xa, &prime));
        let sb = to_dh_bytes(&ya.modpow(&xb, &prime));
        assert_eq!(sa, sb);
    }

    /// The prime is the spec's to the digit - a slip in reading P_HEX would
    /// otherwise show up only as handshakes that never complete.
    #[test]
    fn dh_prime_is_768_bits() {
        let p = dh_prime();
        assert_eq!(p.bits(), 768);
        assert_eq!(p.to_bytes_be().len(), DH_LEN);
        assert_eq!(p.to_str_radix(16).to_uppercase(), P_HEX);
    }

    // Full handshake between our initiator and a minimal MSE responder over an
    // in-memory duplex, then a payload byte each way through the RC4 wrappers.
    #[test]
    fn mse_handshake_roundtrip() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let info_hash = [0x42u8; 20];
            let (a, b) = tokio::io::duplex(4096);
            let (mut ar, mut aw) = tokio::io::split(a);

            // Responder side (B) running the peer half of the handshake.
            let responder = tokio::spawn(async move {
                let (mut br, mut bw) = tokio::io::split(b);
                let prime = dh_prime();
                let g = BigUint::from(2u32);

                // Read A's Ya.
                let mut ya = [0u8; DH_LEN];
                br.read_exact(&mut ya).await.unwrap();

                // Send our Yb.
                let mut xb = [0u8; 20];
                rand::fill(&mut xb[..]);
                let xb = BigUint::from_bytes_be(&xb);
                let yb = to_dh_bytes(&g.modpow(&xb, &prime));
                bw.write_all(&yb).await.unwrap();

                let s = to_dh_bytes(&BigUint::from_bytes_be(&ya).modpow(&xb, &prime));
                // A encrypts with keyA, so B decrypts A with keyA and encrypts
                // its own side with keyB.
                let mut dec_a = Rc4::keyed(b"keyA", &s, &info_hash);
                let mut enc_b = Rc4::keyed(b"keyB", &s, &info_hash);

                // Read req1 || req2^req3 || ENCRYPT(VC||provide||0||0).
                let mut hashes = [0u8; 40];
                br.read_exact(&mut hashes).await.unwrap();
                let mut block = [0u8; 16];
                br.read_exact(&mut block).await.unwrap();
                dec_a.apply(&mut block);
                assert_eq!(&block[0..8], &VC);
                assert_eq!(&block[8..12], &CRYPTO_RC4);

                // Send ENCRYPT(VC || crypto_select || len(PadD)=0).
                let mut resp = Vec::new();
                resp.extend_from_slice(&VC);
                resp.extend_from_slice(&CRYPTO_RC4);
                resp.extend_from_slice(&[0, 0]);
                enc_b.apply(&mut resp);
                bw.write_all(&resp).await.unwrap();

                // Echo one encrypted payload byte back to A.
                let mut byte = [0u8; 1];
                br.read_exact(&mut byte).await.unwrap();
                dec_a.apply(&mut byte);
                assert_eq!(byte[0], 0x99);
                let mut reply = [0xABu8];
                enc_b.apply(&mut reply);
                bw.write_all(&reply).await.unwrap();
            });

            let (enc, dec) = client_handshake(&mut ar, &mut aw, info_hash).await.unwrap();
            let mut w = EncryptedWrite::new(aw, enc);
            let mut r = EncryptedRead { inner: ar, rc4: dec };

            w.write_all(&[0x99]).await.unwrap();
            w.flush().await.unwrap();
            let mut got = [0u8; 1];
            r.read_exact(&mut got).await.unwrap();
            assert_eq!(got[0], 0xAB);

            responder.await.unwrap();
        });
    }

    // Our production initiator against our production responder: full MSE
    // negotiation (incl. req1 sync + SKEY resolution) then an encrypted
    // payload byte each way through the RC4 wrappers.
    #[test]
    fn initiator_responder_interop() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let info_hash = [0x42u8; 20];
            let (a, b) = tokio::io::duplex(4096);
            let (mut ar, mut aw) = tokio::io::split(a);

            let responder = tokio::spawn(async move {
                let (mut br, mut bw) = tokio::io::split(b);
                // Read the peer's Ya (initiator sends no PadA).
                let mut ya = [0u8; DH_LEN];
                br.read_exact(&mut ya).await.unwrap();
                // A decoy hash plus the real one - SKEY resolution must pick
                // the matching torrent.
                let candidates = [[0x11u8; 20], info_hash, [0x33u8; 20]];
                let (enc, dec, ia) =
                    server_handshake(&mut br, &mut bw, ya, &candidates).await.unwrap();
                assert!(ia.is_empty()); // our initiator sends len(IA)=0
                let mut r = std::io::Cursor::new(ia).chain(EncryptedRead { inner: br, rc4: dec });
                let mut w = EncryptedWrite::new(bw, enc);
                let mut byte = [0u8; 1];
                r.read_exact(&mut byte).await.unwrap();
                assert_eq!(byte[0], 0x99);
                w.write_all(&[0xAB]).await.unwrap();
                w.flush().await.unwrap();
            });

            let (enc, dec) = client_handshake(&mut ar, &mut aw, info_hash).await.unwrap();
            let mut w = EncryptedWrite::new(aw, enc);
            let mut r = EncryptedRead { inner: ar, rc4: dec };
            w.write_all(&[0x99]).await.unwrap();
            w.flush().await.unwrap();
            let mut got = [0u8; 1];
            r.read_exact(&mut got).await.unwrap();
            assert_eq!(got[0], 0xAB);

            responder.await.unwrap();
        });
    }

    #[test]
    fn sync_on_pat_skips_padding() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let pat = [0xDE, 0xAD, 0xBE, 0xEF];
            let mut buf = vec![0x00u8; 37]; // 37 bytes of padding
            buf.extend_from_slice(&pat);
            buf.extend_from_slice(&[0x99, 0x98]); // trailing payload
            let mut cursor: &[u8] = &buf;
            sync_on_pat(&mut cursor, &pat, MAX_PAD).await.unwrap();
            // The reader must now be positioned right after the pattern.
            let mut rest = [0u8; 2];
            cursor.read_exact(&mut rest).await.unwrap();
            assert_eq!(rest, [0x99, 0x98]);
        });
    }

    /// An incoming connection that never sends its handshake is given up on,
    /// so idle connections cannot fill the engine's 256 pending slots and
    /// shut every other incoming peer out.
    #[test]
    fn an_incoming_peer_that_says_nothing_is_dropped() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
        rt.block_on(async {
            let (a, b) = tokio::io::duplex(4096);
            let (br, bw) = tokio::io::split(b);
            let _silent = a;
            let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
            let got = IncomingMseTransform { require: false }
                .transform(addr, vec![], Box::new(br), Box::new(bw))
                .await;
            let err = got.err().expect("a silent peer was waited on forever");
            assert!(format!("{err:#}").contains("took too long"), "{err:#}");
        });
    }

    /// librqbit takes the handshake from a single read, so the reader the
    /// transform hands back must yield all 68 bytes at once - not just the 20
    /// it peeked, which is what dropped every plaintext incoming peer.
    #[test]
    fn a_plaintext_peer_gets_its_whole_handshake_in_one_read() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (a, b) = tokio::io::duplex(4096);
            let (br, bw) = tokio::io::split(b);
            let (_ar, mut aw) = tokio::io::split(a);

            let mut handshake = BT_PSTR.to_vec();
            handshake.extend_from_slice(&[7u8; HANDSHAKE_LEN - 20]);
            aw.write_all(&handshake).await.unwrap();

            let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
            let (mut r, _w) = IncomingMseTransform { require: false }
                .transform(addr, vec![], Box::new(br), Box::new(bw))
                .await
                .unwrap();
            let mut buf = [0u8; 256];
            let n = r.read(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], &handshake[..]);
        });
    }

    #[test]
    fn plaintext_prefix_is_the_bt_pstr() {
        // The detection constant must equal a real BitTorrent handshake prefix.
        assert_eq!(BT_PSTR.len(), 20);
        assert_eq!(BT_PSTR[0], 19);
        assert_eq!(&BT_PSTR[1..], b"BitTorrent protocol");
    }

    /// A peer beside us on the LAN proves nothing about the internet.
    ///
    /// This is the whole correctness of the reachability indicator: local
    /// service discovery hands us inbound connections that never crossed a
    /// router, so counting one would show "reachable" on a machine whose
    /// firewall blocks every incoming packet.
    #[test]
    fn only_peers_from_the_internet_count_as_reachability() {
        let addr = |s: &str| s.parse::<SocketAddr>().expect(s);

        for local in [
            "127.0.0.1:6881",          // loopback
            "10.0.0.5:6881",           // private
            "192.168.1.20:6881",       // private
            "172.16.4.9:6881",         // private
            "169.254.10.1:6881",       // link-local
            "100.64.3.7:6881",         // carrier-grade NAT
            "0.0.0.0:6881",            // unspecified
            "[::1]:6881",              // loopback v6
            "[fe80::1]:6881",          // link-local v6
            "[fc00::1]:6881",          // unique-local v6
            "[fd12:3456::1]:6881",     // unique-local v6
        ] {
            assert!(
                !is_from_internet(&addr(local)),
                "{local} is not the internet"
            );
        }

        for public in [
            "8.8.8.8:6881",
            "1.1.1.1:51413",
            "203.0.114.9:6881",        // just outside the documentation range
            "100.128.0.1:6881",        // just past carrier-grade NAT
            "[2001:4860:4860::8888]:6881",
            "[2a00:1450:4009:81f::200e]:6881",
        ] {
            assert!(
                is_from_internet(&addr(public)),
                "{public} is the internet"
            );
        }
    }

    /// The counter only moves for peers that came from outside.
    #[test]
    fn the_counter_ignores_local_peers() {
        let before = inbound_from_internet();

        // Same arithmetic the transform does, without standing up a socket.
        for a in ["192.168.0.2:6881", "127.0.0.1:6881"] {
            if is_from_internet(&a.parse().unwrap()) {
                INBOUND_FROM_INTERNET.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        assert_eq!(inbound_from_internet(), before, "local peers must not count");

        for a in ["8.8.4.4:6881", "[2606:4700::1111]:6881"] {
            if is_from_internet(&a.parse().unwrap()) {
                INBOUND_FROM_INTERNET.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        assert_eq!(inbound_from_internet(), before + 2, "public peers must count");
    }
}
