# NanoTorrent patches on librqbit

Currently vendored: **librqbit 9.1.0**, **librqbit-tracker-comms 9.1.0**,
**librqbit-peer-protocol 9.1.0**, **librqbit-upnp 9.1.0** and
**librqbit-dualstack-sockets 0.7.0**.

The first four share librqbit's version number; the sockets crate is
versioned separately and moves on its own schedule.

These are unmodified copies of the **published** crates from crates.io (so all
their dependencies still resolve from crates.io) plus the patches in
`../../patches/`, wired up via `[patch.crates-io]` in `../../Cargo.toml`.

Most of them are visibility-only: they expose read access to data the engine
already maintains, or add an option that defaults to `None`/`false` so the
engine behaves exactly as upstream when NanoTorrent doesn't ask for anything.
The ones that do change behaviour, and the bug fixes, are marked as such in the
**Kind** column of the table below - which is the list, rather than a second
copy of it here that goes stale every time a patch lands.

`build.rs` checks at compile time that every patch is present and fails with
instructions if a re-vendor dropped one.

## Applying

The patches are **ordered**: each is a diff from the state the previous one
left behind, so they must be applied lowest number first. The suffix picks the
crate - `*-comms.patch` to `vendor/librqbit-tracker-comms`,
`*-peerproto.patch` to `vendor/librqbit-peer-protocol`, `*-upnp.patch` to
`vendor/librqbit-upnp`, `*-sockets.patch` to `vendor/librqbit-dualstack-sockets`,
and everything else to `vendor/librqbit`.
`tools/update-librqbit.ps1` applies them all in name order and reports any that
no longer land cleanly.

| # | Patch | Files | Kind |
| --- | --- | --- | --- |
| 0001 | engine visibility | 2 | visibility only |
| 0002 | stream transform seams | 5 | opt-in seam |
| 0003 | per-torrent toggles | 3 | opt-in flags |
| 0004 | proxy scope | 1 | opt-in flags |
| 0005 | tracker stats (+ `-comms`) | 2 + 1 | additive |
| 0006 | session persistence | 1 | **bug fix** |
| 0007 | flush bitfield on pause | 1 | **bug fix** |
| 0008 | BitTorrent v2 (+ `-peerproto`) | 6 + 1 | opt-in seams |
| 0009 | hybrid dual-swarm announce | 2 | **behaviour** |
| 0010 | fast extension (+ `-peerproto`) | 2 + 1 | **behaviour** |
| 0011 | synthetic peer | 1 | opt-in seam |
| 0012 | upload-only (BEP 21) | 1 | **behaviour** |
| 0013 | Windows UDP resets (`-sockets`) | 1 | **bug fix** |
| 0014 | Windows bind-to-interface (`-sockets`) | 3 | **behaviour** |
| 0015 | torrent path escape | 1 | **security** |
| 0016 | files not created until a torrent starts | 5 | **behaviour** |
| 0017 | settable file priority ordering | 2 | opt-in seam |
| 0018 | a tier for trackers added by hand | 2 | **bug fix** |
| 0019 | swarm participation and v2 seeding | 13 | **behaviour** |
| 0020 | containing directory for an explicit output folder | 1 | **behaviour** |
| 0021 | finished and paused torrents release their files | 8 | **bug fix** |
| 0022 | drive-prefixed path components refused | 1 | **security** |
| 0023 | axum only with the HTTP API | 1 | packaging |
| 0024 | announce by tier, BEP 12 (+ `-comms`) | 1 + 1 | **behaviour** |
| 0025 | in-flight piece indices | 2 | visibility only |
| 0026 | check data on a re-add while staying paused | 2 | opt-in flags |
| 0027 | `.!nT` on incomplete files | 10 | opt-in flags |
| 0028 | libtorrent's padded end-of-torrent block | 2 | **bug fix** |
| 0029 | already managed, by hash only (upstream) | 1 | **bug fix** |
| 0030 | HAVE for every piece (upstream) | 1 | **bug fix** |
| 0031 | v2 on every add | 3 | **bug fix** |
| 0032 | write guard | 2 | **security** |
| 0033 | a hybrid in both swarms from its first start | 1 | **bug fix** |
| 0034 | v2 hashes from live peers and from the disk | 5 | **behaviour** |
| 0035 | which connections are v2 | 2 | **bug fix** |
| 0036 | a torrent's folder follows its form | 1 | **bug fix** |
| 0037 | PEX libtorrent takes, naming incoming peers (+ `-peerproto`) | 2 + 1 | **bug fix** |
| 0038 | encrypted peers from a hybrid's v2 swarm | 1 | **bug fix** |
| 0039 | UPnP forwards UDP too (+ `-upnp`) | 1 + 1 | **behaviour** |

## 0001 - engine visibility

Read access to state the engine already maintains. No behaviour change.

- `ManagedTorrent::with_chunk_tracker` from `pub(crate)` to `pub`, for the
  piece progress bar (chunk tracker → `get_have_pieces()`).
- `TorrentStateLive::per_peer_have_pieces() -> Vec<(SocketAddr, u64)>`, an
  additive method reading each live peer's `bitfield.count_ones()`, for real
  seed counts and the availability column.

## 0002 - the stream transform seams

The injection point that lets feature code (protocol encryption) live in the
NanoTorrent crate instead of in patches. Adds, in `stream_connect.rs`:

- `pub trait StreamTransform` + `SessionOptions::stream_transform` - every
  *outgoing* peer stream is passed through the transform (addr + info_hash +
  boxed read/write halves) right after connect, before the BitTorrent
  handshake. Consumed by `bittorrent::mse::MseTransform`.
- `pub trait IncomingStreamTransform` + `SessionOptions::incoming_transform` -
  the same for every *accepted* stream, in `Session::check_incoming_connection`,
  before the handshake is read. Consumed by
  `bittorrent::mse::IncomingMseTransform`. The transform gets *all* active
  info-hashes because the incoming info-hash is not known until the (possibly
  encrypted) handshake has been read - the MSE responder resolves the peer's
  SKEY against them.

Behaviour is unchanged when both options are `None` (the default).

Two mechanical details:

- librqbit 9 reads peer sockets through its own `AsyncReadVectored` trait
  (`BoxAsyncReadVectored`). The transforms deal in a plain
  `BoxAsyncRead`/`BoxAsyncWrite` pair instead, because a cipher layer has to
  see one contiguous byte stream anyway; the connector wraps the result back up
  with the crate's own `into_vectored_compat()`. `type_aliases::BoxAsyncWrite`
  is made `pub` for the same reason.
- `StreamConnector::connect` keeps its upstream body under the name
  `connect_raw`; the public `connect` is a thin wrapper that takes the
  info-hash and applies the transform.

## 0003 - per-torrent toggles (PeX, anonymous mode)

Two flags, one patch: both are a `bool` on `SessionOptions` threaded through to
`ManagedTorrentOptions` and read in `torrent_state/live/mod.rs`, they touch the
same three files at the same anchors, and upstream moving any of those breaks
them together anyway.

- `disable_pex` gates both PeX directions: stops spawning
  `task_send_pex_to_peer` and ignores incoming `UtPex` messages. Wired to the
  `libtorrent.enable_pex` preference (inverted).
- `anonymize` makes `PeerHandler::update_my_extended_handshake` clear the
  client version (`handshake.v = None`) so peers can't fingerprint the client
  by it. The other half of anonymity - a random peer id with no `-NT-`
  fingerprint - is done app-side in `build_session_options`. Wired to the
  `libtorrent.anonymous_mode` preference. (UDP tracker announces already send
  no client IP, so there is nothing to suppress there.)

Both default to `false` = upstream behaviour.

## 0004 - proxy scope

Adds `SessionOptions::proxy_peers` / `proxy_trackers` / `proxy_hostnames` (all
default `false`) so a configured SOCKS proxy can be applied selectively,
matching PicoTorrent's (and libtorrent's) `proxy_peer_connections` /
`proxy_tracker_connections` / `proxy_hostnames`. Upstream applies a set
`ConnectionOptions::proxy_url` to *both* the peer connector and the reqwest
HTTP-tracker client unconditionally; now the connector proxy is gated on
`proxy_peers`, the reqwest proxy on `proxy_trackers`, and `proxy_hostnames`
upgrades the reqwest proxy to `socks5h` (proxy-side DNS). UDP tracker announces
are never proxied (a librqbit limitation). Wired to the `libtorrent.proxy_*`
preferences.

## 0005 - per-tracker announce stats (Trackers tab)

Surfaces the seeders/leechers/interval each tracker returns (the upstream
crates receive them, then throw them away) so the UI can show a
PicoTorrent-style Trackers tab. This one spans both crates, hence the two patch
files under the same number.

`0005-tracker-stats-comms.patch` (**librqbit-tracker-comms**) adds
`TrackerStat` + `SharedTrackerStats` (a shared `HashMap<url, stat>`), a
`tracker_stats` field on `TrackerComms`, a `tracker_stats` parameter on
`TrackerComms::start`, and records stats in the HTTP and UDP announce paths: on
success `status="Working"`, seeders/leechers and `next_announce = now +
interval`; on error `fails += 1` and the error text. `tracker_one_request_udp`
gains the announce `Url` as a parameter - purely as the stats key, since one URL
can resolve to both a v4 and a v6 address and is then announced to twice, but
the UI shows one row per URL.

> `status` stays **empty** until the first announce settles. Don't be tempted to
> seed it with `"Updating..."`: `tracker_rows` turns a missing/empty status into
> its own `tracker_updating` string, so an English placeholder here would show
> untranslated in all 76 languages. `"Working"` is the one literal the UI
> matches on and translates; anything else passes through as an error message.

`0005-tracker-stats.patch` (**librqbit**) adds a
`tracker_stats: Mutex<HashMap<Id20, SharedTrackerStats>>` field on `Session`,
registered per torrent in `make_peer_rx`, plus the public
`Session::tracker_stats_snapshot(info_hash)` accessor and a
`pub use tracker_comms::TrackerStat` re-export in `lib.rs`. Also a second
registry `tracker_tiers: Mutex<HashMap<Id20, Vec<Vec<Url>>>>`, populated at the
`.torrent` add path from `torrent.meta.announce_list` (librqbit otherwise
flattens tiers into an unordered list), exposed via
`Session::tracker_tiers_snapshot(info_hash)` so the UI can group by tier.

> IMPORTANT: the stats-map registration in `make_peer_rx` must REUSE a stable
> per-info_hash `Arc` (`entry().or_default()`), never re-`insert` a fresh one -
> on startup a torrent is re-announced more than once, and a fresh insert
> orphans the map the live announcer writes to (UI stuck on "Updating").

## 0006 - session persistence (behavioural: two real bug fixes)

**fsync the session index before renaming it.**
`JsonSessionPersistenceStore::flush` writes `session.json.tmp` and renames it
over `session.json` without ever flushing it. The rename is atomic for the
directory entry, but the file's data blocks are not guaranteed to have reached
disk, so a crash or power loss in between leaves a valid name pointing at zero
bytes.

That is fatal on the next start: `new` treats a *missing* index as an empty
session but an *unreadable* one as an error, so the whole app fails with
`error deserializing session database: EOF while parsing a value at line 1
column 0` and cannot be started again. Adds `tmp.sync_all()` between the write
and the rename. `src/bittorrent/session.rs::quarantine_unreadable_session_index`
is the other half - it moves an already-corrupt index aside so existing broken
profiles can start. Both are needed: this patch prevents it, that function
recovers from it.

**`next_id` must reserve an id, not report one.** Upstream's `next_id` takes a
*read* lock and returns `max(existing ids) + 1`. That reserves nothing: N
concurrent `add_torrent` calls all read the same state and all receive the same
id. `Session::add_torrent` then treats a colliding id as an existing torrent:

```rust
if t.info_hash() == info_hash || *eid == id {
    return Ok(AddTorrentResponse::AlreadyManaged(id, handle));
}
```

So selecting five different torrents in the Add dialog added the first and
reported the other four as `AlreadyManaged` - naming the first one, because that
is the handle the id matched. One torrent appeared and four vanished without an
error. The non-persistent path never had this: it uses `next_id.fetch_add`. The
store now keeps its own `AtomicUsize`, seeded from the loaded database, so the
persistent path behaves the same. Ids are monotonic and never reused, which also
stops a deleted id from colliding with a later add.

Covered by `session::tests::concurrent_adds_all_land`, which fails with "only 1
of 5 concurrent adds landed" when this is reverted. Note that the test must
enable persistence - with `persistence: None` it passes either way, which is
exactly why this went unnoticed.

## 0007 - flush the have-bitfield when pausing (behavioural)

The per-torrent `.bitv` file - the record of which pieces have been downloaded
AND hash-checked - is an mmap. It is written back in exactly two places: every
`FLUSH_BITV_EVERY_BYTES` (16 MB) of completed pieces, and once when the torrent
finishes.

`TorrentStateLive::pause` moves the piece tracker into `TorrentStatePaused`
without flushing, and pause is also the shutdown path. So up to 16 MB of
verified pieces can exist only as dirty pages. A clean exit survives on the
kernel writing the mapping back; a crash, a power cut or a force-kill does not.

The piece DATA is already on disk - only the record of having verified it is
lost. The torrent therefore comes back a few pieces short of complete, with a
file that is fully allocated and plays almost to the end. If the swarm still has
those pieces it silently re-downloads them; if it does not, the torrent never
finishes and a Force recheck is the only way out.

`pause()` now calls `try_flush_bitv()` while the tracker is still owned by the
live state. Not in `Drop`: a failed msync should be logged, not swallowed.

## 0008 - BitTorrent v2 (BEP 52)

Four parts that are useless apart, so they share a number. NanoTorrent's half
of all of it lives in `src/bittorrent/v2.rs`.

### The piece verification seam

The seam BitTorrent v2 hangs off. Adds `src/piece_verify.rs` with:

```rust
pub trait PieceVerifier { fn hasher(&self, piece_index: u32) -> Option<Box<dyn PieceHasher>>; }
pub trait PieceHasher   { fn update(&mut self, buf: &[u8]); fn verify(self: Box<Self>) -> bool; }
```

plus `AddTorrentOptions::piece_verifier` (threaded to `ManagedTorrentOptions`)
and the wiring in `file_ops.rs`.

Why the whole accumulate-then-compare step is the seam, rather than just the
hash function: a v1 piece hash is SHA-1 of the piece's bytes, looked up by index
in the `pieces` blob. A v2 piece hash is the root of a SHA-256 merkle subtree
over the piece's 16 KiB blocks - not a hash of the piece, and not in `pieces`
either. Parameterising the digest would not have been enough.

`update_hash_from_file` now takes a `&mut dyn FnMut(&[u8])` sink instead of a
concrete hasher, so one read loop feeds either path, and an internal `PieceHash`
enum picks between the engine's `Sha1` + `compare_hash` and a plugged-in
verifier. With no verifier installed the behaviour is byte-for-byte what it was.

### Identity overrides

Two `AddTorrentOptions` fields, both `None` by default:
`override_info_hash` and `override_info_bytes`.

A v2-only torrent is handed to the engine in a **v1-shaped** form it can
actually drive (`bittorrent::v2::synthetic_v1`: the same files, BEP 47 padding
files to keep every file starting on a piece boundary, and a filler `pieces`
blob that only has to be the right length because 0008 does the real checking).
That synthetic dict must never become the torrent's identity:

- BEP 52 says a v2-only torrent is known on the wire, to trackers and in the
  DHT by its **SHA-256 info hash truncated to 20 bytes**. `override_info_hash`
  restores that, so the swarm we join is the right one.
- BEP 9 metadata exchange must serve the **genuine** info dict, since peers
  verify what they receive against that hash. `override_info_bytes` restores
  that.

Together they are what keeps the synthetic model strictly local. Neither
changes anything for a v1 or hybrid torrent.

> This is the pragmatic half of v2 support. The thorough version is v2 metainfo
> parsing inside `librqbit-core` (`meta version`, `file tree`, `piece layers`,
> optional `pieces`, a v2-aware `Lengths`), which means vendoring a third crate
> and touching the types every other crate is built on. These two fields buy
> the same result for v2 **.torrent files** at a fraction of the maintenance
> cost, which is the right trade while this is a patch rather than a fork. What
> it does not buy is v2 **magnets** - see the README.

### The hash messages (`0008-bittorrent-v2-peerproto.patch`)

Applies to **`vendor/librqbit-peer-protocol`**, the third vendored crate. Adds
peer messages 21 (`hash request`), 22 (`hashes`) and 23 (`hash reject`), and
the v2 handshake bit.

BEP 52 names the fields of these messages but never states their widths or
byte order. The layout implemented here is libtorrent's, from
`src/bt_peer_connection.cpp` - which is what is actually spoken on the network:

```
hash request (21) / hash reject (23)     53 bytes
  <u32 len=49><u8 id><pieces_root: 32><base: u32><index: u32>
  <length: u32><proof_layers: u32>
hashes (22)
  the same 48-byte header, then N hashes of 32 bytes
```

All integers big-endian. The handshake bit is `reserved[7] & 0x10`, exposed as
`Handshake::supports_v2()` / `set_supports_v2()`.

The patch carries its own tests (`mod bep52_tests`), which assert the byte
offsets literally rather than only round-tripping - a round-trip test agrees
with a wrong format quite happily. Run them with:

    cargo test --manifest-path vendor/librqbit-peer-protocol/Cargo.toml bep52

One free side effect: before this, a peer sending message 21/22/23 produced
`UnsupportedMessageId` and the connection was dropped. Now the message parses
and librqbit's catch-all ignores it, so v2-capable peers stay connected.

> **This patch is the wire format only.** It is not wired into a conversation
> yet - see below.

### Magnet metadata

Three things stopped a v2-only magnet dead in `peer_info_reader`:

1. The assembled info dict is checked with **SHA-1** against the torrent's info
   hash. A v2-only torrent's hash is a truncated SHA-256, so a perfectly good
   info dict was thrown away as corrupt.
2. The dict is then parsed as `TorrentMetaV1Info`, which a v2 dict is not.
3. Even with both fixed there would be no piece hashes: `piece layers` is NOT
   part of the info dict, and has to be fetched from the peer with the BEP 52
   hash messages (the `-peerproto` half of this patch).

All three are decided by knowledge the engine does not have, so this adds one
seam - `MetadataInterceptor` - that owns all of it while the engine keeps
driving the conversation. It is asked, in order: does this info dict match the
hash; what else should I request from this peer; here is an answer, are we
done; and finally, what should I parse. `None` (the default) is exactly
upstream behaviour.

The bytes RETURNED are always the originals - they are what peers verify
against the info hash over BEP 9, and what gets persisted. Only the model the
engine drives is substituted.

NanoTorrent's implementation is `bittorrent::v2::V2Magnet`, which is installed
as the interceptor AND as the torrent's `PieceVerifier`, so the piece layers it
collected are exactly what pieces are later checked against. One object plays
both parts precisely so the two cannot disagree.

## 0009 - hybrid dual-swarm announce

A hybrid torrent has two identities - the v1 SHA-1 info hash and the v2
SHA-256 one truncated to 20 bytes - and they are two separate swarms, on the
same trackers and the same DHT. librqbit models a torrent as having exactly one
`info_hash`, used for the DHT lookup, the tracker announce AND for matching
incoming connections, so a hybrid was only ever present in its v1 swarm: half
the peers holding the identical data were invisible, and the ones we did find
were only those still on v1.

Adds `ManagedTorrentShared::secondary_info_hash` (from
`AddTorrentOptions::secondary_info_hash`, `None` for v1 and v2-only torrents),
makes the peer stream the merge of a lookup under each hash, and lets an
incoming handshake match either one.

Outgoing connections keep using the primary (v1) hash. Anyone in the hybrid's
v2 swarm necessarily holds the hybrid info dict - a v2-only torrent of the same
files has a different info dict and therefore a different hash - so they know
the v1 hash too and accept a v1 handshake. That avoids having to tag every
discovered peer with the swarm it came from, which is where this would
otherwise become a far larger change.

> One wrinkle worth knowing: the Trackers tab reads announce stats keyed by the
> primary hash (patch 0005), so the seeder/leecher numbers it shows are the v1
> swarm's. The second announce happens and finds peers; it just is not counted
> in that column.

## 0010 - BEP 6 fast extension

`0010-fast-extension-peerproto.patch` adds the five messages and the
handshake bit; `0010-fast-extension.patch` makes them mean something.

```
suggest piece  (0x0D)  <len=5><id><piece: u32>
have all       (0x0E)  <len=1><id>
have none      (0x0F)  <len=1><id>
reject request (0x10)  <len=13><id><index: u32><begin: u32><length: u32>
allowed fast   (0x11)  <len=5><id><piece: u32>
```

Handshake bit `reserved[7] & 0x04`. This is deliberately all-or-nothing:
fast messages are only ever exchanged when BOTH peers set the bit, so parsing
them without advertising would be dead code, and advertising without the
semantics would leave peers waiting.

Advertising obliges three things, all met:

- the first message must be bitfield / have all / have none. We always send a
  bitfield, which is compliant;
- a request we will not serve must be answered with `reject request` rather
  than ignored. Those paths used to drop the connection, which told the peer
  even less;
- outstanding requests must be rejected when we choke. **librqbit never chokes
  anyone** - `Message::Choke` appears only as an incoming handler - so there is
  nothing to do.

Incoming, `have all` / `have none` set the peer's bitfield in one go, and
`reject request` releases that one piece back to the queue instead of waiting
out a timeout (`PieceTracker::release_piece_owned_by`, the single-piece
counterpart of the existing `release_pieces_owned_by`). `suggest piece` and
`allowed fast` are hints; the BEP permits ignoring them, and librqbit picks
pieces by its own strategy.

## 0011 - synthetic peer

One method, `Session::add_synthetic_peer(addr, reader, writer)`: a peer whose
transport is not a socket. It goes through exactly the same
`check_incoming_connection` path a real peer does - the handshake is read and
matched to a torrent as usual - so a synthetic peer cannot skip a check a real
one has to pass.

This is what BEP 19 (WebSeed) hangs off. A web seed is an HTTP server, not a
peer, but everything the engine does *around* a peer is what a web seed needs:
piece picking, chunk tracking, hash verification, rate limiting, stats.
Building a parallel download path would have meant a second implementation of
piece verification, which is the last thing worth having two of. So
`bittorrent::webseed` speaks the peer protocol over a `tokio::io::duplex` and
answers each `Request` from an HTTP range GET; a piece that fails its hash is
discarded and re-fetched exactly as it would be from a bad peer.

The synthetic peer sits on a **loopback** address, which is not an aesthetic
choice: PeX already refuses to pass private addresses on to remote peers
(`torrent_state/live/mod.rs`), so it cannot leak into the swarm.

## 0012 - upload-only (BEP 21)

`upload_only` already existed on the BEP 10 extended handshake struct; it was
simply never set and never read. Setting it tells a peer not to expect us to
download, and reading it lets two seeds stop wasting a connection on each
other.

librqbit already disconnects peers that turn out to hold the whole torrent, but
only once their bitfield has arrived and only when WE finish. This reaches the
same conclusion a round trip earlier, without needing a bitfield at all.

> The extended handshake is sent once, at connect time, so this says "I was
> already complete when we met". BEP 21 permits re-sending it on completion;
> that needs a trigger the engine does not have, and the existing
> bitfield-based disconnect already covers finishing mid-connection.

## 0013 - Windows UDP resets (`0013-windows-udp-connreset-sockets.patch`)

Applies to **`vendor/librqbit-dualstack-sockets`**, a fourth vendored crate -
and note it is versioned separately from the librqbit family (0.7.0, not
9.1.0), so `update-librqbit.ps1 -Version` does not cover it.

On Windows a UDP socket that provokes an ICMP error fails the **next**
`recv_from` with a connection error, on a connectionless socket. Unix does not
do this, so code written on Unix treats the error as fatal and stops. The DHT
died 24 ms after startup:

```
INFO  librqbit_dht::dht: starting up DHT with peer id ...
ERROR librqbit_core::spawn_utils: dht finished with error:
      framer failed: Recv(Os { code: 10054, kind: ConnectionReset })
```

One dead bootstrap node is enough, and there is always a dead bootstrap node.
With no DHT, a magnet carrying no trackers can never find a peer - which is how
this was found: a real BitTorrent v2 magnet resolved nothing for four minutes
and never saw a single peer.

Two ioctls are needed, not one. Disabling `SIO_UDP_CONNRESET` alone just moved
the error to `WSAENETRESET` (10052) from a different ICMP message, so
`SIO_UDP_NETRESET` is disabled too. Both are set in `bind_udp`, so this fixes
the DHT, uTP and LSD together.

Measured afterwards: the routing table reaches ~1200 nodes and drives requests
to completion, where before it never grew past what was loaded from cache.

## 0014 - Windows bind-to-interface (`0014-windows-bind-interface-sockets.patch`)

Applies to **`vendor/librqbit-dualstack-sockets`**. Three files.

Upstream implements `SessionOptions::bind_device_name` as `SO_BINDTODEVICE`,
which does not exist on Windows: `BindDevice::new_from_name` is a
`#[cfg(windows)]` stub returning `BindDeviceNotSupported`. So "bind all traffic
to this interface" - the whole point of the VPN half of strict mode - was a
Linux/macOS-only feature, and any Windows user who set one got
*"binding to device is not supported on your OS"* and an app that would not
start.

Windows' equivalent is to bind the socket to the interface's own local
address. That is a real restriction rather than a hint: Windows has defaulted
to the **strong host model** since Vista, so a socket bound to the tunnel's
address can only leave by the tunnel.

The awkward part is the seam. Upstream's is `bind_sref(&socket)` - "apply
yourself to this socket" - and both call sites bind the socket themselves
immediately afterwards, so binding an address inside `bind_sref` collides with
the bind that follows. The patch therefore adds `BindDevice::bind_ip(is_v6)`,
which answers *which address should this socket bind to* and returns `None`
everywhere `SO_BINDTODEVICE` already does the job. `bind_sref` becomes a no-op
on Windows instead of an error.

The three edits:

- **`bind_device.rs`** - the Windows `new_from_name` resolves the adapter name
  (case-insensitively; Windows shows people names nobody retypes exactly) to
  its addresses, skipping loopback and link-local, since 169.254/16 is what an
  adapter has when it has nothing. A routable IPv4 address is required, and its
  absence is an error rather than a fallback to an unbound socket.
- **`connect.rs`** - outgoing connections bind the device address as their
  source. Upstream only binds at all when a source port was requested, which
  would have left the source address unconfined; with a device present the bind
  is unconditional.
- **`socket.rs`** - two hunks. Listeners bind the device address instead of the
  requested wildcard; only the address is replaced, so the family check after
  the bind still holds. And the family is now chosen *before* the socket is
  created: an **unspecified** `[::]` request against a device with no IPv6 is
  downgraded to IPv4. Several callers ask for `[::]` unconditionally - the UDP
  tracker client and the DHT among them - and one hunk here fixes all of them,
  where chasing the call sites would have meant patching two more crates. A
  specific address is never rewritten.

A family the device has no address in is a hard error on Windows, never a
silent fall back to the unspecified address - that fallback *is* the leak this
exists to prevent.

Note that `SessionOptions::ipv4_only` does not reach the peer listener:
`ListenerOptions` has its own copy, and the session-level flag feeds only the
stream connector and the DHT. NanoTorrent sets both (`build_session_options`).

**One socket carries one address**, so this cannot be dualstack: a listener
pinned to a v6 address stops accepting v4 without saying so. `netguard::decide`
therefore forces `ipv4_only` on Windows whenever an interface is bound. No v6
at all is no v6 leak, and it keeps the behaviour predictable; the cost is that
a v6-capable tunnel does not carry v6 on Windows.


## 0015 - torrent path escape (`0015-torrent-path-escape.patch`)

**Security fix.** A malicious `.torrent` could write outside the save folder on
Windows.

`TorrentMetaV1Info::validate` (librqbit-core) rejects a `..` component and any
component containing `/` or `\`, which is the path traversal everyone tests
for. It does **not** reject a drive prefix. On Windows `PathBuf::push` replaces
the whole buffer when the pushed path carries one, so a file named
`C:evil.txt`:

1. passes validation - no `..`, no separator;
2. becomes `PathBuf::from("C:evil.txt")` in `to_pathbuf`;
3. and in `FilesystemStorage::init`, `full_path.push(relative_path)` **throws
   the output folder away**, leaving `C:evil.txt` - a path relative to the
   current directory of drive C.

The file is then created with `OpenOptions`. Demonstrated against a real
session: with the guard removed, adding such a torrent with the save folder in
`%TEMP%` created `C:\Coding\nanotorrent\evil.txt`, the process working
directory. A file dropped next to the executable is a DLL-planting primitive,
and it needs nothing but a torrent someone was handed.

The patch adds `safe_join`, which refuses any relative path whose components
are not all `Component::Normal` - no prefix, no root, no `.`, no `..` - and
routes `init`, `remove_file` and `remove_directory_if_empty` through it. It is
deliberately at the storage layer: that is the last thing between a torrent's
idea of a filename and `open()`, and it covers magnets, whose metadata arrives
from peers long after the torrent was added.

Two lesser Windows oddities are *not* rejected, because neither leaves the save
folder: `name:stream` creates an NTFS alternate data stream attached to a file
inside it, and a reserved device name such as `CON` resolves to a device rather
than a file. Both are worth revisiting; neither is an escape.

Reported upstream-shaped rather than upstream-fixed: the root cause is in
librqbit-core's `validate`, which NanoTorrent does not vendor. Guarding at the
storage layer fixes it here without vendoring a fifth crate.

The regression test lives in the app (`src/core/netguard.rs`, `path_escape`)
rather than here, because a vendored crate's own tests cannot run - it is not a
workspace member and cargo refuses to test it for want of dev-dependencies.

## 0019 - swarm participation and v2 seeding

Three changes that all answer the same question - what NanoTorrent gives back
to a swarm rather than takes from it - which is why they are one patch. Each
has its own marker in `build.rs`, so a re-vendor that drops the patch is caught
whichever of the three you go looking for.

### Peer source attribution

`Session::make_peer_rx` merges the DHT, LSD, tracker and initial-peer streams
into one `PeerStream`, and every producer yields a bare `SocketAddr` - so by
the time a peer is added there is no way to say what found it. `PeerStream`
now carries `(SocketAddr, PeerSource)`, each producer tags its own items at
the point of creation, and the tag is stored on the `Peer`.

`TorrentStateLive::peer_counts_by_source` reports connected peers per source,
and how many of them are seeds. That is what fills the seeds/leeches columns
on the DHT/LSD/PeX rows of the Trackers tab, which were status-only before.

`dht_utils::read_metainfo_from_peer_receiver` had to change with it: its `seen`
set became a map, so peers consumed while resolving a magnet keep the source
that found them when they are handed back to the live stream. Without that,
every peer a magnet found during resolution would be filed as "initial" -
which is exactly the case where knowing it was the DHT matters most.

### Answering BEP 52 hash requests

`HashProvider` is the mirror of `MetadataInterceptor`: that one ASKS for hashes
when resolving a v2 magnet, this one ANSWERS when a peer asks us. An incoming
`hash request` used to fall into the unsupported-message branch and be ignored,
which leaves the asking peer waiting for a reply that never comes - the one
outcome BEP 52 rules out. It is now answered from the provider, or rejected
with a `hash reject` when we hold no layers for that file.

`WriterRequest::Hashes` carries the answer as owned bytes, because `Hashes`
borrows its buffer and `WriterRequest::Message` is `Message<'static>` - the
same reason `UtMetadata` is its own variant.

Installing a provider is also what sets the v2 handshake bit, through
`PeerConnectionHandler::advertises_v2`. The bit is a promise to answer, so a
torrent with nothing to serve does not make it: NanoTorrent skips files that
fit in a single piece, since their `pieces root` IS their only piece hash and
no peer needs to ask.

The hashes themselves come from the app (`src/bittorrent/v2.rs`, `V2Hashes`),
because for a torrent added from a `.torrent` the piece layers travel OUTSIDE
the info dict and only whoever parsed the file has them. Requests below the
piece layer are refused rather than guessed: those hashes are not in the file
at all, and could only be produced by re-hashing the data.

### Rarest-first piece selection

The picker took the first candidate in iteration order - file priority, then
first piece, last piece, then the middle. That is a good order for streaming
and a poor one for the swarm: every peer makes the same choice, so the rare
pieces stay rare and a torrent with few seeds can lose its last copy.

`pick_rarest` chooses the rarest piece the peer can actually serve, within the
most wanted file that still has one. Rarity is compared only within a file
rank, so priorities still decide which file gets attention, and ties keep the
earlier candidate, so the first/last-piece behaviour survives wherever rarity
does not discriminate - which is most of the time in a healthy swarm.

Availability is a count of connected peers per piece, rebuilt on a two-second
timer rather than incremented from `bitfield`, `have`, `have all`, `have none`
and every disconnect path. Five call sites are five chances to leak a count,
and a leaked count never heals; a rebuild cannot drift. Staleness costs
nothing here - this orders a choice between pieces we are going to download
anyway, and is never a correctness input.

`pick_rarest` is public and generic over the piece type so the rule can be
tested from the app, where tests actually run - see the note under 0015 about
why a vendored crate's own tests cannot. The cross-check there compares it
against an exhaustive search over 200 generated queues.

## What is still missing for v2

Downloading is complete, for `.torrent` files and magnets alike, and seeding
answers hash requests (0019). Patch 0031 made all of it survive a restart, and
lets a v2-only magnet serve the layers it fetched. What is left:

- **Leaf-layer hash requests are rejected.** A `.torrent` carries the piece
  layer, not the 16 KiB block layer, so those hashes could only be produced by
  reading and hashing the data itself (spill does: under an upload slot, one
  piece at most, checked against the piece hash first). libtorrent asks for
  them only to find the bad block in a piece that failed; resolving a magnet
  wants the piece layer.
- **A hybrid without `piece layers`** - every hybrid magnet - joins both
  swarms but serves no hashes. spill rebuilds the layers from the finished,
  SHA-1-verified data; that would be a full read of the payload.
- **A hybrid's two halves are not checked against each other.** spill refuses
  a hybrid whose v1 and v2 file lists disagree, and checks both hashes per
  piece when it has the layers. We verify the v1 half only.

**The proof-hash count** (fixed alongside 0031, in `src/bittorrent/v2.rs`):
`proof_layers` counts from the base layer, and the uncles inside the requested
run's own subtree are not sent - libtorrent's `merkle_tree::get_hashes`, and
`hash_picker::add_hashes` throws away any answer with another count. We had
counted from the run's root, which agreed with itself in every test and with
libtorrent only for runs of two. libtorrent asks for a whole piece layer as
`{count: N, proof_layers: log2(N) - 1}`, which we rejected for any file of
three or more pieces; and for files over 512 pieces we asked libtorrent for
too few uncles to verify what it sent. Found by comparing with spill, which is
interop-tested against libtorrent 2.1.2. A single-hash request (libtorrent 2.1
sends them) is answered too, with its own sibling first.

Also worth knowing: the hash exchange was first checked against libtorrent's
source only, and seeding a `.torrent` against libtorrent 2.0.11 over loopback
with a client that had the piece layers already. Since 0034/0035 it has run
against a live libtorrent 2.0.11 both ways - piece layers fetched from it and
served to it (`a_hybrid_magnet_trades_layers_with_libtorrent`); see 0035 for
what that found.

## Retired patches

Kept here so nobody re-derives them. These numbers do not appear in
`../../patches/` any more; the surviving patches were renumbered 0001-0007 at
the librqbit 8 → 9 bump.

| Was | What it did | Why it's gone |
| --- | --- | --- |
| 0002 | per-peer have-pieces | folded into 0001 - one hunk, same purpose |
| 0005 | incoming stream transform seam | folded into 0002 - most of what it did by hand (carrying boxed read/write halves through `CheckedIncomingConnection` and `manage_peer_incoming` instead of a raw `TcpStream`) is how librqbit 9 already works, since uTP streams are not `TcpStream` either |
| 0007 | anonymous mode | folded into 0003 - identical shape to the PeX toggle, same three files, same anchors |
| 0009 | `#![allow(mismatched_lifetime_syntaxes)]` in `lib.rs` | librqbit 9.0.1 builds warning-free on current rustc, which is exactly the condition the patch named for its own deletion |
| 0010 | Windows short-read/short-write fix in `FilesystemStorage` | **fixed upstream.** `pread_exact` now loops and turns `Ok(0)` into `UnexpectedEof` instead of discarding the byte count, and `pwrite_all` advances buffer and offset instead of rewriting `buf` at the same offset every pass. The code moved to `storage/filesystem/opened_file.rs` (`OurFileExt`) |
| 0014 | quiet an upstream warning (`unused variable: name`) | **subsumed by the patch that now holds the number.** It renamed the unused `name` argument of the Windows `BindDevice::new_from_name` stub to `_name`; today's 0014 replaces that stub with an implementation that *uses* the argument, so there is no warning left to quiet and the two would collide on the same lines. The number was reused rather than left as a hole, on the same rule as the earlier consolidations |
| 0011 | our own name in the BEP 10 extended handshake | **available upstream.** librqbit 9 has `SessionOptions::client_name_and_version`, so the `CLIENT_NAME` static is gone and `build_session_options` sets the option instead |

A second consolidation followed, once the v2 and BEP 6 work was in: what had
grown to fifteen numbers became eleven, on the rule **one number = one
feature**. The v2 seams (piece verification, identity overrides, hash messages,
magnet metadata) were four patches that are useless apart, and the fast
extension was a wire format and its semantics that must ship together or not at
all. A feature spanning crates now writes a second file under the SAME number
with a `-comms` or `-peerproto` suffix, the way 0005 always did.

> The suffix is `-peerproto`, not `-peer`, because `-peer` collided with a
> librqbit feature legitimately called `synthetic-peer` and routed it to the
> wrong crate. It failed loudly rather than silently, but only by luck.

## New in librqbit 9 and deliberately not turned on

librqbit 9 gained uTP (`librqbit-utp`) and local service discovery
(`librqbit-lsd`). `build_session_options` pins `ListenerMode::TcpOnly` and
`disable_local_service_discovery: true`, so NanoTorrent puts exactly what it
put on the network before. Both would need a Preferences switch, a README/BEP
table update and a privacy-policy line before being enabled - turning them on
silently would change what the app broadcasts. LSD in particular defaults to
`true` in the settings database, so wiring its (currently disabled) checkbox up
would switch it on for every existing profile at once.

## BitTorrent v2 (BEP 52) in librqbit 9.0.1

Measured against the 9.0.1 sources, not assumed. **Upstream has nothing usable
yet** - it added the types it will need and stopped. Patches 0008 and 0009 are
NanoTorrent's own v2 support, built on top of that gap; this section is what is
NOT there, so nobody goes looking for it.

Present:

- `librqbit_core::hash_id::Id32`, a 32-byte hash with `truncate_for_dht()`.
  Used by exactly one thing: `Magnet` parsing of `urn:btmh:`, exposed as
  `Magnet::as_id32()`.
- `librqbit_sha1_wrapper::ISha256`, with both backends (crypto-hash and
  aws-lc-rs) implemented. **Nothing in the stack calls it.**
- 17 BEP 52 error variants in `librqbit_core::Error` (`V2MissingFileTree`,
  `V2PieceLayersRootMismatch`, `V2InvalidPieceLength`, …). **Every one is
  declared and never constructed.**

Absent:

- `file_tree`, `meta_version`, `piece_layers` and `pieces_root` do not appear in
  `torrent_metainfo.rs` at all - the metainfo parser has no v2 fields.
- No merkle tree code anywhere in any of the crates.
- No BEP 52 wire messages. `librqbit-peer-protocol` implements message ids 0-8
  and 20; BEP 52 needs 21 (hash request), 22 (hashes) and 23 (hash reject), plus
  its own handshake reserved bit - the only reserved bit checked today is
  BEP 10's.
- No v2 identity plumbing: `Session`, `ManagedTorrent`, `TorrentMetadata`, the
  persistence store, the DHT and the trackers are all `Id20`.

What NanoTorrent does about it, all of it in `src/bittorrent/v2.rs`:

- reads the v2 metainfo (`file tree`, `piece layers`, per-file `pieces root`),
- checks every `piece layers` entry against its file's `pieces root` - the
  layer travels OUTSIDE the info dict, so the info hash does not cover it and
  this is the only thing stopping a peer supplying hashes of its own choosing,
- verifies pieces by re-deriving their merkle subtree root, through 0008,
- and hands the engine a v1-shaped model with the real identity restored
  through 0009.

Hybrid torrents are untouched by all of this: their v1 half is what every
client uses, and it is what we have always used.

The one thing still out of reach is **v2 magnets**, and that is a protocol
limit rather than a plumbing one: a magnet gets you the info dict over BEP 9,
but `piece layers` is not in the info dict. Fetching it needs the BEP 52 hash
messages (peer protocol ids 21/22/23), which `librqbit-peer-protocol` does not
implement - a fourth crate to vendor. Without them there are no piece hashes
for any file bigger than one piece, so nothing can be verified.

## Updating to a new librqbit release

One command - it downloads both published crates, replaces these folders,
re-applies the patches in order and bumps the version in Cargo.toml:

    powershell -File tools\update-librqbit.ps1              # latest
    powershell -File tools\update-librqbit.ps1 -Version x.y.z

If a patch no longer applies cleanly (upstream moved the code), the script says
which one. Before re-applying it by hand, check whether upstream has since done
the job itself - that is how 0010 and 0011 were retired. Then regenerate the
`.patch` file by diffing the pristine crate against the patched one and
rewriting the paths to `a/` and `b/`. Remember that the patches are sequential:
regenerating one means diffing against the state after its predecessor, not
against pristine.

**9.0.1 → 9.1.0 (NanoTorrent 0.4.8).** Re-cut by rebasing the patches, one
commit each, from pristine 9.0.1 onto pristine 9.1.0 and diffing each commit
again - a three-way merge, where plain `git apply` reported 21 of 30 failing
because each failure cascades into everything after it. Four real conflicts,
all neighbouring additions, and one API change:

- 0019: upstream fixed the incoming handshake path to read the *peer's*
  handshake for the extension bits instead of our own, renaming ours to
  `my_handshake`. The v2 bit now sets on `my_handshake`.
- 0010: 9.1.0 caches a per-peer `seeder` flag that must be refreshed on every
  bitfield change, so `update_bitfield` takes the piece count. BEP 6 `have
  all`/`have none` passes it.
- 0021's file had been a diff against an earlier revision of itself since it
  was committed, so the chain could not be replayed past 0020 even on 9.0.1.
  It was recovered as the vendored tree minus 0022-0026, reverse-applied.

Long term these should be submitted upstream as PRs so this folder can be
deleted again. 0006 and 0007 are ordinary bug fixes and should go first.

## 0016 - files are not created until a torrent starts

`Session::add_torrent` called `storage_factory.create_and_init` for every
torrent, and `init` opens - creating where missing - every file the torrent
has. That ran whether or not the torrent was being added paused.

Restoring a session adds the whole list paused and resumes whatever was
running, so this fired for every torrent on every start. For a torrent whose
data had been deleted or moved to another drive it did real damage: the empty
files it had just made failed the fast-resume validation, the bitfield was
thrown away, a full check found nothing, and a completed torrent came back at
0% with a directory of empty files where its download used to be.

A torrent added paused now gets `create` without `init`: the storage object
exists, no file is touched. `TorrentStateInitializing` carries a
`storage_deferred` flag through to `TorrentStatePaused`, and while it is set
the initial check does no disk I/O at all - no fast-resume validation, no
checksum pass, no setting of file lengths. The stored bitfield is taken at face
value, which is what makes a paused torrent still show its progress.

Starting such a torrent routes back through `Initializing` with a real
`create_and_init`, so the files are created and the check that was skipped runs
then - which is where it belongs, and which keeps a torrent from seeding data
it has not verified. A torrent paused from the live state is not deferred: its
files are already open, and resuming must not re-check them.

Covered by `a_paused_add_creates_no_files` and
`starting_a_paused_torrent_creates_its_files` in `src/bittorrent/session.rs`.

## 0017 - a settable file priority ordering

`TorrentStateLive` decides which file to ask for next from a list of file
indices, most wanted first. Upstream builds that list once, sorting by
filename, with a `TODO: make it configurable` on the line above it. This is
that TODO.

`ManagedTorrent::set_file_priorities` hands a new ordering to a live torrent.
Anything the caller leaves out keeps its own place behind what was named, so
the result is always a complete permutation - the picker walks the list
assuming every file is on it exactly once, and a short list would otherwise
mean files it never reached.

Live torrents only, and silent for the rest: a paused torrent is asking for
nothing, so it has no queue to reorder, and it takes the ordering up when it
goes live.

This is the "High / Maximum" half of per-file priority. The "Skip" half needs
no patch - it is `update_only_files`, which upstream already exposes and which
the Files tab has always used for its include toggle.

## 0018 - a tier for trackers added by hand

`AddTorrentOptions::trackers` extends the flat announce list, and patch 0005
separately records the announce TIERS so the Trackers tab can group by them.
Those two never met: a tracker added by hand joined the flat list - it was
announced to, correctly - but the tab lists tiers, so it was invisible. The
setting worked and looked like it had done nothing, which is the worst of both.

Custom trackers now get a tier of their own, appended after the ones the
.torrent declared. That is also where they belong: they are not part of any
tier the file specified, and putting them in one would misrepresent the
fallback order the file asked for.

Found by adding a tracker in the UI and watching the list not change, with the
row present in `torrent_tracker` and the re-add visible in the log.

The same patch fixes the other half, found the same way: restarting made an
added tracker disappear again. `SerializedTorrent::into_add_torrent` used the
stored tracker list ONLY when rebuilding a magnet - a torrent restored from its
.torrent bytes threw it away, so every start forgot the additions. It is now
handed over as custom trackers in both branches. The file's own trackers are in
that list too and therefore arrive twice, which costs nothing:
`ManagedTorrentShared::trackers` is a HashSet.

A third change, from the same round of testing: `AddTorrentOptions` gained
`replace_trackers`. Without it `trackers` only ever EXTENDS the file's announce
list, so a tracker baked into the .torrent could never be taken away - "remove
tracker" was a button that could not work, and "edit" would have left the old
URL beside the new one. The announce list is not part of the info dict, so
replacing it changes nothing about the torrent's identity.

Under `replace_trackers` the FILE still owns the tier grouping: the tiers it
declared are kept, minus anything no longer in the list, and whatever it never
mentioned goes in a tier of its own after them. Collapsing to one flat tier
would have lost the fallback order on every restored torrent rather than only
on edited ones - which matters because the restore path sets this flag too, so
that a removal survives a restart.

## 0020 - the containing directory applies to an explicit output folder too

librqbit decides the containing directory in
`get_default_subfolder_for_torrent`: one file goes straight into the folder,
several get a directory named after the torrent. That is the rule every client
follows and the one people expect.

It only ran for the session's DEFAULT folder. An explicit
`AddTorrentOptions::output_folder` took a different branch of the same match
and was used verbatim - so every torrent NanoTorrent added, which always names
a folder, skipped the rule entirely. A single file landed correctly by
accident; a multi-file torrent emptied itself into the save path, one loose
episode at a time, with nothing to say it had gone wrong.

`output_folder_subfolder` applies the rule to an explicit folder as well. It is
opt-in because the two kinds of add want opposite things: a FRESH add names a
destination and wants the rule, while every re-add - moving storage, relocating
a torrent, changing its trackers - points at data that is already somewhere and
must use that folder exactly as given.

Deciding it here rather than in the caller is what makes it work for a magnet.
The name and the file count come from the metadata, which for a magnet does not
exist until peers have been asked for it - long after the caller has had to say
where the torrent goes.

The folder is left alone when it is already named after the torrent, whether
because the user picked that folder or because the torrent is being re-added
after this happened once. Without that check the data would sink a level deeper
every time, into `Season 1/Season 1/Season 1`.

## 0021 - finished and paused torrents let go of their files

A download that had finished could not be opened by anything else until
NanoTorrent exited: the archive was there, and the archiver said it was in use.

`FilesystemStorage::init` opens every file `.read(true).write(true)` and keeps
that handle for as long as the torrent exists, in every state. Rust's own handle
is permissive - `CreateFileW` with `FILE_SHARE_READ | WRITE | DELETE` - so the
problem is not what we forbid, it is what we hold: another program that opens
the file with `dwShareMode = FILE_SHARE_READ`, which is what archivers and media
players overwhelmingly use, is saying "others may read this, nobody may write
it", and our `GENERIC_WRITE` handle contradicts that. `CreateFileW` fails their
open with `ERROR_SHARING_VIOLATION`. Nothing is locked in any byte-range sense;
a write handle simply exists and is enough.

`take()` looks like the escape hatch and is not. It moves the open handles into
a replacement object (`OpenedFile::take_clone` does `std::mem::take` on the
`Option<File>`) and that object is what `TorrentStatePaused` holds - so pausing
moves the handles, it does not close them. Which is why the symptom survived
stopping the torrent as well as seeding it.

So the handles are given up when they are not needed, and taken back when they
are:

- `TorrentStorage::release_write_access`, default no-op, forwarded through
  `Box<U>` and the three middleware wrappers. Not `take()`: the storage stays
  fully usable, and writing again is allowed.
- `FilesystemStorage` implements it by reopening each file `.read(true)`, which
  drops the read-write handle. It keeps going past a failure and reports the
  last one, so one unreadable path cannot strand the rest.
- `OpenedFile::lock_for_write` replaces upstream's `try_mark_sparse` as the
  single accessor on the write path (`pwrite_all`, `pwrite_all_vectored`,
  `ensure_file_length` - `set_len` is a write too). It still does the windows
  sparse marking, and on top of that reopens read-write if write access was
  released. Because every write goes through it, nothing has to predict whether
  a released file will be written to again - a re-check finding corruption, a
  newly selected file, a stream of an unselected file all just work.

Three callers release:

- `TorrentStateLive::on_piece_completed`, once the chunk tracker reports
  finished. Deliberately after the state lock is dropped: it opens files, and
  that lock is on the hot path.
- `TorrentStateLive::new`, when the chunk tracker says the torrent was already
  complete. A torrent resumed complete never completes a piece, so nothing else
  would ever release what `init()` opened.
- `TorrentStateLive::pause`, on the storage `take()` just returned. Resuming
  goes straight from Paused to Live without re-initializing the storage, so the
  first write after a resume is what reopens read-write.

Release is **per file**, which is what upstream's stale comment in
`on_piece_completed` - "if we have all the pieces of the file, reopen it read
only" - has always asked for, above a loop that discarded the per-file remaining
count. The count is now read: at zero that file will not be written again, so it
alone is released. A finished episode in a season pack stops being held open
while the rest of the pack is still downloading.

Which is why `release_write_access` takes `Option<usize>` - `Some(id)` for one
file, `None` for all of them - and why there are three triggers rather than one:

- `on_piece_completed` releases the file whose last byte just landed.
- `TorrentStateLive::new` releases every file already complete when the torrent
  starts. A resume, or a check that found data, completes no pieces, so the first
  trigger would never reach those; `ChunkTracker::new` has already filled in
  `per_file_have_bytes` by then, which is exactly the question.
- `pause` releases all of them, because a paused torrent writes nothing.

The whole-torrent sweep on finishing is kept as a belt. Every selected file was
released as it completed, so it is nearly always redundant - it costs one sweep
at a single event per torrent, and the alternative to redundancy here is a file
left write-open for the rest of the session.

Two tests. The one in `storage/filesystem/opened_file.rs` lives with the code it
tests and does **not** run under this repo's `cargo test`: librqbit is a
`[patch.crates-io]` path dependency, not a workspace member, and cannot compile
standalone because its sibling crates are patched too.

The one that does run is
`bittorrent::session::tests::a_complete_file_stops_being_held_open_for_writing`,
in the NanoTorrent crate, going through a real `Session`: a two-file torrent with
file 0's data already on disk and file 1 absent, asserting that file 0 becomes
openable with `dwShareMode = FILE_SHARE_READ` and that file 1 does not. Confirmed
to fail with the per-file release disabled - its first version passed either way,
because it probed `<dir>/pair/a.bin` on the assumption that the torrent name
becomes a containing directory. It does not: that is patch 0020's opt-in
`output_folder_subfolder`, which the test does not set.


## 0022 - a torrent naming a drive prefix is refused outright

The companion to **0015**, and the reason both exist is worth stating.

0015 guards `safe_join`, which sits between a torrent's idea of a filename and
`OpenOptions::open`. Every filesystem operation in `FilesystemStorage` goes
through it, so a `.torrent` whose path component is `C:` cannot write outside
the download folder. That end is closed and stays closed.

What 0015 does not do is make `FileInfo::relative_filename` itself safe. It is a
plain `PathBuf` on a public struct, and everything that is not the storage layer
reads it directly: the file list, the streaming endpoint, and - the one that
found this - `Session::file_path`, which the details panel's "Open file" uses.
That joined it onto the output folder with no guard at all, so a torrent naming
`C:` as a component could make Open file hand an arbitrary existing file on
another drive to the system's default handler. One reader, one gap; there will
be more readers.

So this patch moves the same check to where the names first become paths, in
`TorrentMetadata::new`, which already returns `anyhow::Result`. Past that point
`relative_filename` cannot hold anything but plain components, and a reader is
safe without remembering to be.

The mechanism is the one 0015 uses, for the same reason. Windows path
components may carry a **prefix**, and `PathBuf::push` discards everything built
so far when the pushed component has one:

```
Path::new(r"D:\Downloads\t").join("C:")          ->  "C:"
push("C:"); push("Windows"); push("System32")    ->  "C:Windows\System32"
```

`C:` is not `..`, contains no separator, and passes librqbit-core's
`validate()` untouched - and librqbit-core is not vendored, so the check cannot
go where validation lives. `safe_relative_path` requires every component to
parse as exactly one `Component::Normal`: a whitelist rather than a list of bad
shapes, so it covers drive prefixes, UNC and verbatim prefixes, roots, `.` and
`..` on every platform, and keeps covering them as `std` learns new ones.

The torrent is **refused**, not sanitised, and refused at add time rather than
at first write. A torrent naming `C:` as a directory is not one with a typo in
it; and accepting it only to fail every file operation afterwards - which is
what 0015 alone does - tells the user less than declining it does.

Two tests in the NanoTorrent crate, in `bittorrent::session`:
`a_torrent_naming_a_drive_prefix_is_refused` builds the metainfo by hand and
asserts the add fails, and `an_ordinary_nested_torrent_still_adds` is the
control - a whitelist that was too tight would make the first pass and break
every multi-folder torrent there is. Confirmed to fail with
`safe_relative_path` bypassed.


## 0023 - axum is only a dependency when the HTTP API is

Packaging, not behaviour: nothing this patch touches runs.

NanoTorrent takes librqbit with `default-features = false`, so `http-api` is
off and no axum route is ever served. axum was compiled anyway, because two
declarations asked for it unconditionally:

- `[dependencies.axum-extra]` had no `optional = true`, unlike the `axum` block
  immediately above it. `axum_extra` appears in exactly one file,
  `src/http_api/handlers/torrents.rs`, which only exists under `http-api`.
- `[dependencies.librqbit-dualstack-sockets]` asked for `features = ["axum"]`
  always. That feature is what makes the socket implement
  `axum::serve::Listener` (`socket.rs`, behind `#[cfg(feature = "axum")]`) -
  again only useful to the http-api.

Both moved into the `http-api` feature list. Six crates leave the build:
`axum`, `axum-core`, `axum-extra`, `matchit`, `serde_html_form` and
`serde_path_to_error` - 106 lines off `Cargo.lock`.

`tower` and `tower-http` stay: reqwest needs them, and reqwest is not optional
here.

Nothing to test beyond the build, which is the test - with `http-api` off the
crate compiles without axum present, and with it on the feature list puts both
back. `cargo tree -e normal -i axum` is the check.

## 0024 - announce by tier, not all at once (BEP 12)

Spans both crates, like 0005.

The announce list is a list of TIERS, and patch 0005 already recorded them so
the Trackers tab could group by them - but the announcer never saw them.
`TrackerComms::start` took a flat `HashSet<Url>` and pushed every tracker into
one `FuturesUnordered`, so a torrent announced to all of them at once,
forever. Tiers existed in the UI and nowhere else.

What made it more than a plumbing job: each tracker's monitor retries with
`ExponentialBuilder::without_max_times()`. It never returns. A dead tracker is
retried up to every ten minutes for as long as the torrent is loaded, so
nothing could ever hand over to the next tracker in its tier even if the tier
had been known. Failover needs a tracker to be allowed to fail.

`0024-tracker-tier-failover-comms.patch` (**librqbit-tracker-comms**):

- `start` takes `Vec<Vec<Url>>`.
- `add_tracker` and both monitors take `max_failures: Option<usize>`. `None`
  keeps the old retry-forever behaviour; `Some(n)` lets the monitor return an
  error so its tier can move on. The UDP side counts CONSECUTIVE failures - a
  tracker that answers once has proved it is alive and the count restarts - and
  treats a URL that resolves to both v4 and v6 as up if either answers.
- `run_tier` shuffles a tier once (BEP 12), then runs its trackers in order.
  "Stop at the first that works" needs no success signal: a monitor that is
  announcing happily never returns, so control stays on that tracker until it
  gives up, at which point the next one takes over and the last wraps to the
  first.
- `reconcile_tiers` lines the recorded grouping up with the tracker set that is
  actually live, which differ once trackers have been added or removed by hand.
  Every live URL comes out exactly once; anything the map does not account for
  gets a tier of its own at the end.
- `shuffle`, hand-rolled on `rand::random` rather than pulling in
  `rand::seq::SliceRandom` for one call.

`0024-tracker-tier-failover.patch` (**librqbit**): `session.rs` passes the
recorded tiers through `reconcile_tiers` instead of handing over a flat set.

**One tier is deliberately not treated as a tier.** A great many torrents are
built with every tracker on one line, which bencodes as a single tier that was
never meant as a fallback group; announcing to only one of those would cut the
torrent off from most of its swarm to honour a grouping the author did not
intend. With more than one tier the grouping is deliberate and BEP 12's order
is what was asked for. BEP 12's own wording on this is ambiguous - "all URLs in
each tier must be checked before the client goes on to the next tier" can be
read either way - and this is the failover reading, which is what the spec's
`backup1` example implies and what the fallback order is for.

Tested in the comms crate, not here: `librqbit` is not a workspace member and
needs dev-dependencies, so `cargo test -p librqbit` refuses to run. The tier
reconciliation and the shuffle therefore live in **librqbit-tracker-comms**,
where `cargo test -p librqbit-tracker-comms` does run them.

## 0025 - which pieces are in flight, not just how many

The Overview's pieces bar draws a map: one column per piece, lit where that
piece is held. Colouring a piece that is *on its way* differently needs the
set of in-flight pieces, and an embedder could not reach it.

The data was already there and already public at the bottom:
`PieceTracker::get_inflight`, `is_inflight` and `inflight_count` are all `pub`.
What is not public is the path to a `PieceTracker` - `TorrentStateLive::
get_pieces` is `pub(crate)` - so from outside the crate the in-flight set is
unreachable however public its accessors are. That is the same shape as 0001,
which opened `with_chunk_tracker` for the held-pieces bitfield; this is its
in-flight counterpart.

`0025-inflight-piece-indices.patch` adds two things:

- `PieceTracker::inflight_pieces()` - an iterator over the reserved pieces.
  `inflight_count` answers "how many"; the map needs "which", and the
  `inflight` map's keys are exactly that.
- `TorrentStateLive::inflight_piece_indices()` - the public way in. Takes the
  read lock, and returns **raw `u32` indices** rather than `ValidPieceIndex`,
  which cannot be constructed outside this crate; the caller only compares
  them against a piece count it already holds.

Both return empty rather than erroring when there is no tracker yet: a magnet
still resolving its metadata has nothing in flight, which is what an empty set
says.

One trap worth recording, because it cost a build cycle. `inflight_count`
carries a doc comment and `#[allow(dead_code)]` (it is used only by the
crate's own tests). Inserting the new method immediately above the `pub fn`
line separated that attribute from the function it belonged to and silently
re-attached it to the new one - which compiled, and produced a `dead_code`
warning pointing at `inflight_count` that looked like an upstream problem. The
new method goes ABOVE the doc comment, not between it and the function.

## 0026 - a re-add can check its data while staying paused

0016 made a torrent added paused leave its files alone: `create` without
`init`, no check, the stored bitfield taken at face value. That is right for a
session restore, which is what it was for.

It is wrong for a re-add, and NanoTorrent re-adds a lot: a forced recheck, Set
location, a finished move and a tracker edit all forget the torrent and add it
back from its own bytes, because librqbit has no API for any of them. Forgetting
deletes the stored bitfield. So a PAUSED torrent came back with nothing taken
at face value and no check run - 0% - and stayed there until someone started
it. A forced recheck on a paused, complete torrent turned it into an apparently
empty one, which is the opposite of what was asked.

`0026-verify-while-paused.patch` adds `AddTorrentOptions::verify_paused`.
With `paused` it skips the deferral: real `create_and_init`, the initial check,
then Paused with the result. Session restore never sets it, so 0016 still
holds where it matters. NanoTorrent sets it on every re-add except Set
location when the data was not found there - checking opens the files, which
creates them, and a mistaken folder should not fill up with empty ones.

The second half is in `torrent_state/mod.rs`. A check that ends paused leaves
the files open read-write from `init`, and the Initializing -> Paused transition
is not one of 0021's three release points - `pause` releases, but a torrent
that was never live is never paused. Without the release, a rechecked paused
torrent kept its files unopenable by other programs on Windows, which is the
bug 0021 exists to fix. It releases only when the storage is real; a deferred
one opened nothing.

Covered by `recheck_reads_the_disk` and `set_location_finds_data_moved_by_hand`
in `src/bittorrent/session_live_tests.rs`, which drive a real session.

## 0027 - ".!nT" on files that are not complete yet

NanoTorrent issue #43 asked for qBittorrent's "Append .!qB extension to
incomplete files": a file still downloading carries a suffix, so nothing
mistakes half a file for a whole one. librqbit names a file once, in `init`,
and never again.

`0027-incomplete-extension.patch` adds:

- `TorrentStorage::on_file_completeness(file_id, complete)`, a no-op by default,
  forwarded by the three middlewares (and covered by `assert_forwards_defaults`).
  The engine calls it in two places: for every file at the end of the initial
  check (`initializing.rs`), and for a file whose last piece just completed
  (`live/mod.rs`, next to 0021's per-file write release).
- `FilesystemStorageFactory::incomplete_extension`. With it on, `init` creates
  a missing file as `<name>.!nT`; with it on or off, `init` opens a file under
  whichever name it has on disk, the real one first. `on_file_completeness`
  then renames it to what it should be: the real name when complete or when the
  option is off, `.!nT` otherwise. So switching the option either way corrects
  every torrent at its next check, and a recheck that finds damage in a
  finished file gives it the suffix back.
- `OpenedFile::rename`, which renames the file on disk while it stays open and
  stores the new path for the next reopen (0021 reopens by path). Renaming an
  open file works on unix, and on Windows because std opens with
  FILE_SHARE_DELETE. A name already taken is refused, not overwritten.
- `remove_file` deletes under either name.

Everything outside the storage that joins `relative_filename` itself - Open
file, Move storage, Set location, the folder rename - looks for the `.!nT` name
as well; that is NanoTorrent's side (`on_disk` in `src/bittorrent/session.rs`).
The engine's own HTTP API and streaming are not used by NanoTorrent and were
not changed.

Tests: three in `storage/filesystem/fs.rs` (rename while open, back again,
switched off, name taken) that, like 0021's, do not run under this repo's
`cargo test`; and `incomplete_files_carry_the_extension_until_complete` in
`src/bittorrent/session_live_tests.rs`, which does, against a real session.

## 0028: the end-of-torrent block libtorrent pads

libtorrent 2.0.11 downloading a v2 torrent asks for a full 16 KiB block at the
very end of the data, where the last file stops sooner. BEP 52 allows a request
"truncated by the end of a file"; libtorrent pads instead. The engine took the
oversized request as invalid, `on_download_request` bailed, the peer was
dropped, and libtorrent never finished. Reproduced with four small files: it
stalled at 0.7% with `received Request { index: 3, begin: 0, length: 16384 },
but it is not a valid chunk request`.

`0028-v2-tail-block-request.patch` accepts exactly that request - the last
piece, block-aligned, at most 16 KiB, ending past the data - and answers it
with the real bytes followed by zeros, through a new
`WriterRequest::ReadChunkPadded(chunk, wire_len)`. Every other bad request is
still refused. The upload scheduler's channel carries the length to send, so
the padded block is rate-limited at its full size like any other: a peer
asking for it again and again cannot get past the upload limit.

Test: `seeds_v2_for_an_outside_client` in `src/bittorrent/v2.rs` (ignored)
seeds such a torrent on 127.0.0.1:46991 for an outside client; libtorrent
2.0.11 then downloaded and verified all four files.

## 0029, 0030: two fixes from upstream main, after 9.1.0

Both are on rqbit's main branch but in no release yet (9.1.0, 2026-10-29, is
still the latest). Taken as they are, minus the parts noted.

`0029-already-managed-by-hash-only.patch` is the `session.rs` half of upstream
582a0d9 ("Fix torrents silently not added when adding many concurrently"). An
add whose id matched an existing torrent's returned that torrent's handle as
`AlreadyManaged`, so the add looked successful and nothing was added. Now only
an info-hash match is "already managed", and an id held by a different torrent
is an error. The commit's other half, `json.rs` reserving ids atomically, is
already here as NanoTorrent's own `next_id` fix above; its test needs upstream's
wire-level harness (4491b61), which is not vendored.

`0030-have-for-every-piece.patch` is upstream 374588c: send HAVE for every
completed piece, also one the peer's bitfield already claims. Leaving those out
looked like a client hiding its progress, and anti-leech tools such as
PeerBanHelper's ProgressCheatBlocker ban that. Uploads disabled still sends
none. Its e2e test (`tests/e2e_have.rs`) needs the same harness and was left
out.

## 0031 - v2 on every add, not just the first

Everything that makes a v2 torrent what it is to the engine - the wire hash
(`override_info_hash`), the merkle verifier, the hash provider, a hybrid's
second swarm - is an `AddTorrentOptions` field, and session persistence stores
none of them. It stores the `.torrent` bytes and re-adds from those. For a
v2-only torrent those were the **synthetic** v1 bytes, so a restart brought it
back as a different torrent: the SHA-1 of the synthetic info dict as its hash,
0 %, and filler `pieces` that no piece could ever match. NanoTorrent rebuilds
the engine when Preferences are applied, and forgets and re-adds a torrent for
recheck, move, set location and tracker edits, so all of those did it too.
Hybrids came back in the v1 swarm only, serving no hashes.

Three seams, all `None` by default:

- `SessionOptions::torrent_bytes_hook` (`TorrentBytesHook`) sees the bytes of
  every `.torrent` add, persistence's included, and returns the bytes to parse
  while setting options for that add. NanoTorrent installs `v2::apply`, so a
  v2 torrent is prepared the same way whichever path added it.
- `AddTorrentOptions::override_torrent_bytes` replaces the stored `.torrent`.
  A v2-only torrent keeps its real one, so the next re-add starts from the
  original rather than the model. Exporting the `.torrent` now gives the real
  file too.
- `MetadataInterceptor::torrent_bytes` lets a v2 magnet add the `piece layers`
  it fetched to the `.torrent` the engine builds from the info dict. Without
  them a restart would have an info dict and no way to verify a piece.

Torrents added before this patch and restarted since are already stored as
their synthetic model; nothing in that file says which v2 torrent it was, so
those need adding again from their `.torrent` or magnet.

## 0032 - a write guard the program sets

`safe_join` (patch 0015) keeps a torrent's file names under the output
folder, but nothing kept the output folder itself anywhere in particular.
Whoever adds or moves a torrent picks it: the person at the desktop, but also
the web interface's password and a plugin holding `add` or `storage`. With a
torrent built for it, that is a file of the attacker's choosing at a path of
their choosing - `~/.config/autostart`, a shell profile, the Startup folder,
or NanoTorrent's own `plugins/lib`, whose code every plugin that imports it
runs with that plugin's approved permissions.

`storage::filesystem::set_write_guard(fn(&Path) -> Result<(), String>)`
installs a check `safe_join` asks about every path it joins - every file the
engine opens, creates or deletes for a torrent - and refuses with the reason
it gives. None installed, nothing changes. The list of places lives in
NanoTorrent (`core::writeguard`), which also checks the moves it does with
`std::fs` itself.

## 0033 - a hybrid in both swarms from its first start

A hybrid torrent has two info hashes and a swarm for each. Resuming one built
its peer stream with `make_peer_rx_managed_torrent`, which looks in both
(patch 0008), but `add_torrent_internal` built the first one with
`make_peer_rx` and the primary hash alone. A hybrid added running - every add
from the desktop, the web interface and a plugin, and every torrent at start-up
- announced to its trackers and the DHT under its v1 hash only, so a v2-only
client could not find it until it was paused and resumed, reannounced, or the
program restarted.

The add now merges in a lookup for `opts.secondary_info_hash` the same way,
without the initial peers (handing them to both would only duplicate them).
Only for an add that has its metadata: a magnet's metadata lookup handshakes
with the primary hash, which a peer that knows the torrent only by its v2 hash
turns away.

## 0034 - v2 hashes from live peers and from the disk

Two things BEP 52 has a client do that the hash seam (0008) could not.

**Block hashes.** A peer whose piece failed asks for that piece's 16 KiB
block hashes, to find the bad block. A `.torrent` carries hashes down to the
piece layer only, so those were rejected. `HashProvider` gains `piece_for` -
the one piece whose bytes answer a request below the layer it holds - and
`hashes_from_piece`; the live peer handler reads that piece through the new
`FileOps::read_piece`, if we have it, on the blocking pool, one read per peer
at a time so repeated requests cannot queue up reads of whole pieces. The
embedder checks the bytes against the piece hash before answering.

**Fetching from live peers.** A hybrid added without `piece layers` - every
hybrid magnet - had no v2 hashes, so it served none to v2-only peers and could
not check a piece against its v2 half. They cannot be fetched during the
metadata exchange as a v2 magnet's are (0008): that would hold the magnet up
on every v1-only peer in the swarm. Instead `HashProvider::wanted` gives the
requests to send a live peer whose handshake has the v2 bit, sent after its
extended handshake (and the BEP 21 upload-only disconnect waits while any are
outstanding), and `HashProvider::on_hashes` takes the answers - which the
peer handler used to log as unsupported messages.

**Keeping fetched layers.** Three small additions so the embedder can finish
the job once a hybrid's layers are in: `TorrentStateLive::read_had_piece` (a
piece we have, read whole - the hash-request path above uses it too),
`Session::replace_torrent_bytes` (the same info dict with more around it, put
on the handle for re-adds and stored again in persistence for restarts), and
`ManagedTorrent::hash_provider` (so the embedder can tell which torrent a
provider of its own belongs to - the info hash cannot, with the same torrent
in two sessions, as in tests). NanoTorrent reads back the pieces it had before
the layers came, checks them against v2, then keeps the layers.

**Resolved magnets.** A magnet's torrent never went through
`torrent_bytes_hook` (0031), so the embedder only learnt it was a hybrid at
the next restart. The hook now runs on the resolved metadata, for its options
only, unless a metadata interceptor (a v2 magnet) already set them up; and a
hybrid's secondary swarm is joined once the lookup is done, as 0033 does for
an add from a `.torrent`.

## 0035 - which connections are v2

0008 read the handshake's v2 bit as "this peer speaks v2", and 0034 sent
hash requests to every such peer. That is not what the bit means. BEP 52, as
libtorrent implements it: a connection is v2 when the handshake carries the
v2 (truncated) info hash; the bit on a handshake under a hybrid's **v1** hash
asks to upgrade, and the receiving side upgrades by answering under the v2
hash. libtorrent counts any other connection as v1 and disconnects a peer that
sends it a hash message ("invalid message") - which is what NanoTorrent did on
every connection libtorrent opened to it. Found by the libtorrent interop test
(`a_hybrid_magnet_trades_layers_with_libtorrent`, driven by
`tools/libtorrent-hybrid-peer.py`).

It also turned up a gap in 0009: the session matched an incoming handshake
under a hybrid's v2 hash to the torrent, and `manage_peer_incoming` then
refused it as `WrongInfoHash`, so peers that found us in the v2 swarm were
turned away after all.

Now, in `peer_connection.rs`: an incoming handshake under the v2 hash is
accepted and answered under it; one under a hybrid's v1 hash with the bit is
answered under the v2 hash; anything else is v1 as before. An outgoing
connection also accepts an answer under the v2 hash. Either way the handler
learns the connection is v2 (`on_v2_connection`), and only then does 0034 ask
the peer for hashes. That covers the connections we open, too: our v1
handshake carries the bit, and libtorrent, taking it as v2, answers under the
v2 hash (`associated_info_hash()` follows `protocol_v2`) - the upgrade, seen
from our side. An older client answers under the v1 hash and stays v1. So a
NanoTorrent nobody can connect to, behind NAT, still gets a hybrid's layers
from libtorrent peers it reaches; the interop test's first phase hides its
NanoTorrents from the tracker to check exactly that.

## 0036 - a torrent's folder follows its form

`get_default_subfolder_for_torrent` wrapped the data in a directory named
after the torrent only when it held two or more files. A torrent in the
multi-file form (`files`) with one file in it - which is what a folder with
one file makes - therefore lost its directory: NanoTorrent wrote
`Downloads/track.flac` where qBittorrent, Transmission and libtorrent write
`Downloads/Album/track.flac`, so data downloaded by another client was not
found when the torrent was added over it. Worse, NanoTorrent's own "create
and seed" adds the torrent with the source folder's parent as its save path,
so a one-file folder was looked for beside itself, not found, and downloaded
again instead of seeded.

Now the form decides: single-file form (`length`) gets no directory, the
multi-file form gets one whatever its count. A v2-only torrent has no form,
only its file tree, and libtorrent reads one file at the tree's root as a
single-file torrent, named after that file whatever `name` says; `v2.rs`
builds the engine's view of such a torrent in the single-file form, so
NanoTorrent lays it out as qBittorrent does. Its creator still writes the
folder's name, so "create and seed" seeds that one from inside the folder
(`torrent_create::seed_from`). Re-adds (restart, recheck, move) pass their
folder verbatim and never reach this, so torrents already added stay where
they are. Found by the swarm lab, where every other client disagreed; pinned
by `a_folder_with_one_file_keeps_its_folder` for v1, v2 and hybrid, both the
layout and "create and seed" finding its source.

## 0037 - PEX that libtorrent takes, naming the peers that connected to us

Two halves, both found by the swarm lab, where two libtorrents each told by
the tracker only of NanoTorrent never found each other through its PEX.

**`0037-pex-passes-on-incoming-peers-peerproto.patch`**, to
`vendor/librqbit-peer-protocol`: `UtPex::from_addrs` wrote `added` and
`added6` but never their `added.f` / `added6.f`, the flags byte per peer that
BEP 11 lists. libtorrent's `ut_pex` reads an `added` list only when an
`added.f` of exactly one byte per peer comes with it, and otherwise skips the
list whole - so nothing NanoTorrent passed on over PEX ever reached
qBittorrent, Deluge or any other libtorrent client (its log shows
`<== PEX [ dropped: 0 added: 1 ]` and its peer list stays as it was). Now a
zero flags byte goes with each. `test_pex_roundtrip` checks both are on the
wire.

**`0037-pex-passes-on-incoming-peers.patch`**: `task_send_pex_to_peer` built every message from `live_outgoing_peers`, the
peers this client dialled. Those that connected to it were never passed on -
and a client others can reach has mostly those. libtorrent passes them on at
the port each gives as `p` in its extended handshake.

Now `on_extended_handshake` keeps an incoming peer's listen address (its IP,
that port) on its `LivePeerState`, and the PEX sender adds every live peer's
to the outgoing ones, leaving out the recipient itself. The address goes with
the live state, so a disconnect drops it with nothing else to keep in step.
`pex_passes_on_peers_that_connected_to_us` connects two peers, the first
naming a listen port, and waits for the second's PEX to name it.

## 0038 - encrypted peers from a hybrid's v2 swarm

The MSE responder works out which torrent an encrypted peer wants from
`HASH('req2', SKEY)`, trying each torrent's hash in turn - and was offered
only `info_hash()`, a hybrid's v1 hash. A peer that found the hybrid in its
v2 swarm keys MSE on that swarm's hash, the SHA-256 truncated to 20 bytes
(libtorrent does), matched nothing and was dropped before its handshake was
read: patch 0033 and 0035 let it in in plaintext only. Now the hybrid's
`secondary_info_hash()` is offered too.
`an_encrypted_peer_from_a_hybrids_v2_swarm_gets_in` connects encrypted under
each hash, with incoming encryption required; without the patch the v2 one
fails the MSE handshake.

## 0039 - UPnP forwards UDP too

Applies to **`vendor/librqbit-upnp`** (`-upnp`), a fifth vendored crate, and
to librqbit.

The forwarder leased the listening port for TCP and nothing else: the SOAP
request had `<NewProtocol>TCP</NewProtocol>` written into it. Behind a home
router that left uTP (same port, UDP) and the DHT (its own UDP port)
unreachable from outside even with UPnP on - only TCP peers could connect in.

**`0039-upnp-forwards-udp-upnp.patch`**: a `PortProtocol` the mapping is sent
with, and `UpnpPortForwarder::with_udp(ports)` to lease UDP ports alongside.
`new` keeps upstream's meaning, its ports TCP. And the mappings are described
as `NanoTorrent` rather than `rust UPnP`, which is the name a router's
port-forwarding page lists them under.

**`0039-upnp-forwards-udp.patch`**: the session hands the forwarder the
listening port as UDP when the uTP listener is up, and the DHT's bound port
when there is a DHT.

The swarm lab's scenario U checks it against a gateway on its NAT router: the
router is asked for TCP and UDP on the listening port, and a uTP-only peer
outside connects in through the mapping.

## 0040 - UPnP with IGDv2 routers

Applies to **`vendor/librqbit-upnp`** (`-upnp`).

The forwarder searched for `WANIPConnection:1` and then used only a service
of exactly that type from the router's description. An IGDv2 router answers
the search - UPnP has a device answer for any lower version of what it
offers - but describes the service as `WANIPConnection:2`, so nothing was
forwarded at all, by a router that would have.

**`0040-upnp-igdv2-upnp.patch`**: either version is taken, and the request
names the version the router listed (version 2 still has `AddPortMapping`,
and some routers check the namespace).

IGDv2 is also what offers `WANIPv6FirewallControl`, the UPnP way to open a
router's IPv6 firewall. That is not in the engine: NanoTorrent asks for it in
`src/bittorrent/portmap.rs`, beside PCP, with this crate's SSDP discovery.
The swarm lab's scenario U has an `igdv2` router for both.

## 0041 - speed limits under 16 KB/s

The limiter is a `governor` token bucket holding one second's worth of bytes,
and it was asked for a whole block at a time: 16 KiB to download one, the
block plus its header to upload one. `governor` does not wait for a request
bigger than the bucket - it refuses it at once (`InsufficientCapacity`), the
peer task ended with that error, and the peer was dropped. So any download
limit under 16 KB/s stopped downloading altogether, and any upload limit
under about 16 KB/s stopped seeding - including the small "alternative"
limits people set for when they need the line for something else.

**`0041-rate-limits-below-one-block.patch`**: a request bigger than the
bucket waits for its bytes a bucketful at a time, which keeps the rate what
was set. Found by a test that wanted a slow peer at 1 KiB/s and got none;
`session_live_tests` now checks a 4 KiB/s download from a seeder limited to
4 KiB/s up.

One floor remains: the engine drops a peer that has sent nothing for 10
seconds - its only way of noticing a stalled one - and a block cannot be
asked for until the limit has let 16 KiB through. Under about 2 KB/s that
takes longer than 10 seconds, so the connection is dropped before the block
is requested and the transfer still does not move.

## 0042 - UPnP answers are untrusted

Any host on the LAN can answer the SSDP search the UPnP forwarder sends every
minute, and the client then fetched whatever description its `LOCATION`
named and parsed it. Found in a security review, and reproduced:

- The description is parsed by serde through `Device` -> `DeviceList` ->
  `Device`, which recurses with no limit. About 1,500 levels of nesting
  (30 KB) overflowed the stack, and a stack overflow aborts the whole
  process - with port forwarding on by default, any machine on the network
  could crash the client, again every minute.
- The description and every SOAP reply were read whole, with no timeout.
- `LOCATION` and the control URLs inside a description could name any
  address, so an answer could aim this client's GETs and AddPortMapping
  POSTs at any host; a description listing thousands of services started a
  never-ending task for each.

**`0042-upnp-untrusted-answers-upnp.patch`** (`vendor/librqbit-upnp`):
every request has a 5-second timeout and reads at most 64 KiB; XML nested
deeper than 32 is refused before serde sees it (real gateway descriptions
nest about 10 deep); `LOCATION` must be the address that answered and a
control URL the same host as its description; and at most 8 services are
kept forwarded. NanoTorrent's own IPv6 firewall lookup (`portmap.rs`) goes
through the same `discover_services` and applies the same host rule.
`portmap::tests::a_hostile_upnp_answer_is_refused_not_obeyed` serves a
2,000-deep description, a 200 KB one and a normal one; without the depth
check the test process aborts.
