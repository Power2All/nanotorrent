"""The libtorrent end of `a_hybrid_magnet_trades_layers_with_libtorrent`.

Run it, then the test, with the same folder (python 3.12, libtorrent 2.0.11):

    python tools/libtorrent-hybrid-peer.py DIR &
    NT_LT_DIR=DIR cargo test --bin nanotorrent-gui \
        a_hybrid_magnet_trades_layers_with_libtorrent -- --ignored

Everything stays on 127.0.0.1 over TCP, with DHT, LSD, UPnP and NAT-PMP off.

1. Makes two files and a hybrid .torrent with libtorrent's own creator, so
   the pad files and the layout are libtorrent's and not NanoTorrent's.
   Seeds it, and writes DIR/x.torrent and DIR/magnet.
2. Announces to the test's loopback tracker once it writes DIR/tracker,
   and connects to each NanoTorrent session that writes DIR/<tag>.port, so
   that session can download the magnet and fetch the piece layers from
   libtorrent. Every outgoing connection the seeder makes goes into
   DIR/lt-outgoing.txt, one port a line, so the test can show it never
   reached a NanoTorrent the tracker hid - one "behind NAT".
3. When DIR/serve.port appears, a second, empty libtorrent session adds the
   magnet and connects to that NanoTorrent and nothing else, so every byte
   and every v2 hash it gets comes from NanoTorrent. It writes DIR/lt2.json:
   whether it finished, whether the bytes match, and whether its v2 merkle
   tree of each file is complete and verified - every 16 KiB leaf hash held,
   equal to the block's SHA-256, and marked verified.

This libtorrent build logs no peer messages, so the hash requests themselves
are seen from NanoTorrent's side: RUST_LOG=librqbit=trace and --nocapture.
"""
import hashlib
import json
import os
import sys
import time

import libtorrent as lt

d = os.path.abspath(sys.argv[1])
NAME = 'hybrid-lt'
FILES = [('a.bin', 9 * 16384 + 300, 3), ('b.bin', 6 * 16384, 4)]
LIMIT = time.time() + 600


def settings(port):
    return {
        'listen_interfaces': f'127.0.0.1:{port}',
        'enable_dht': False,
        'enable_lsd': False,
        'enable_upnp': False,
        'enable_natpmp': False,
        'allow_multiple_connections_per_ip': True,
        # TCP only: the test's NanoTorrents have uTP off (its default), and
        # libtorrent trying uTP first only adds connect timeouts. uTP between
        # the two is the swarm lab's scenario F.
        'enable_outgoing_utp': False,
        'enable_incoming_utp': False,
        'alert_mask': lt.alert.category_t.storage_notification
        | lt.alert.category_t.error_notification
        | lt.alert.category_t.peer_notification
        | lt.alert.category_t.connect_notification,
    }


def log_alerts(session, who):
    for a in session.pop_alerts():
        if isinstance(a, lt.peer_connect_alert) and 'outgoing' in a.message():
            with open(os.path.join(d, 'lt-outgoing.txt'), 'a') as f:
                f.write(f'{a.endpoint[1]}\n')
        print(who, type(a).__name__, a.message(), flush=True)


def wait_for(what, ok):
    while not ok():
        if time.time() > LIMIT:
            sys.exit(f'timed out waiting for {what}')
        time.sleep(0.2)


def ones(bits):
    """Set bits in a resume-file bitfield, whichever way it is spelled."""
    if set(bits) <= set(b'01'):
        return bits.count(b'1')
    return sum(bin(b).count('1') for b in bits)


def v2_trees_verified(handle, session):
    """Per file: libtorrent's merkle tree holds every leaf - the SHA-256 of
    each 16 KiB block - and marks them all verified. A torrent added from a
    magnet keeps these in its resume data, not its torrent_info; the bindings
    do not expose merkle_trees, so the resume file is read instead."""
    handle.save_resume_data(lt.save_resume_flags_t.save_info_dict)
    deadline = time.time() + 30
    while time.time() < deadline:
        for a in session.pop_alerts():
            if isinstance(a, lt.save_resume_data_alert):
                resume = lt.bdecode(lt.write_resume_data_buf(a.params))
                trees = [t for t in resume.get(b'trees', []) if t.get(b'hashes')]
                out = {}
                for (name, _, _), tree in zip(FILES, trees):
                    data = open(os.path.join(src, name), 'rb').read()
                    leaves = b''.join(
                        hashlib.sha256(data[i:i + 16384]).digest() for i in range(0, len(data), 16384)
                    )
                    n = len(leaves) // 32
                    out[name] = leaves in tree[b'hashes'] and ones(tree.get(b'verified', b'')) >= n
                print('libtorrent v2 trees:', out, flush=True)
                return out
        time.sleep(0.1)
    return {}


# 1. The data and the torrent.
src = os.path.join(d, 'seed', NAME)
os.makedirs(src, exist_ok=True)
for name, length, seed in FILES:
    with open(os.path.join(src, name), 'wb') as f:
        f.write(bytes((i * 31 + seed) & 0xFF for i in range(length)))
fs = lt.file_storage()
lt.add_files(fs, src)
ct = lt.create_torrent(fs, 4 * 16384)  # hybrid: libtorrent 2's default
lt.set_piece_hashes(ct, os.path.join(d, 'seed'))
with open(os.path.join(d, 'x.torrent'), 'wb') as f:
    f.write(lt.bencode(ct.generate()))
ti = lt.torrent_info(os.path.join(d, 'x.torrent'))
assert ti.info_hashes().has_v1() and ti.info_hashes().has_v2(), 'not a hybrid'

seeder = lt.session(settings(46992))
h = seeder.add_torrent({'ti': ti, 'save_path': os.path.join(d, 'seed')})
wait_for('the seeder to check its data', lambda: h.status().is_seeding)
with open(os.path.join(d, 'magnet'), 'w') as f:
    f.write(lt.make_magnet_uri(ti))
print('seeding', NAME, flush=True)

# 2. Seed to every NanoTorrent that asks, until one asks to be downloaded from.
connected = set()
announced = False
serve = os.path.join(d, 'serve.port')
tracker = os.path.join(d, 'tracker')
while not os.path.exists(serve):
    if not announced and os.path.exists(tracker) and open(tracker).read().strip():
        h.add_tracker({'url': open(tracker).read().strip(), 'tier': 0})
        h.force_reannounce()
        announced = True
        print('announcing to', open(tracker).read().strip(), flush=True)
    for name in os.listdir(d):
        if name.endswith('.port') and name != 'serve.port':
            port = int(open(os.path.join(d, name)).read().strip() or 0)
            if port and port not in connected:
                h.connect_peer(('127.0.0.1', port))
                connected.add(port)
                print('connected to', name, port, flush=True)
    log_alerts(seeder, 'seeder')
    time.sleep(0.5)
    if time.time() > LIMIT:
        sys.exit('timed out waiting for serve.port')
seeder.pause()

# 3. A libtorrent with nothing but the magnet and NanoTorrent.
time.sleep(0.5)
port = int(open(serve).read().strip())
leecher = lt.session(settings(46993))
atp = lt.parse_magnet_uri(open(os.path.join(d, 'magnet')).read())
atp.save_path = os.path.join(d, 'leech')
h2 = leecher.add_torrent(atp)
deadline = time.time() + 120
while not h2.status().is_seeding and time.time() < deadline:
    h2.connect_peer(('127.0.0.1', port))
    log_alerts(leecher, 'leecher')
    time.sleep(1)
st = h2.status()
result = {'complete': st.is_seeding, 'state': str(st.state), 'progress': st.progress}
if st.is_seeding:
    result['bytes_equal'] = all(
        open(os.path.join(d, 'leech', NAME, n), 'rb').read() == open(os.path.join(src, n), 'rb').read()
        for n, _, _ in FILES
    )
    trees = v2_trees_verified(h2, leecher)
    result['v2_verified'] = len(trees) == len(FILES) and all(trees.values())
with open(os.path.join(d, 'lt2.json'), 'w') as f:
    json.dump(result, f)
print('libtorrent leecher:', result, flush=True)
