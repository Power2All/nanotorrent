"""A libtorrent 2.0.11 peer for the lab, controlled over HTTP on
127.0.0.1:9000 (reached with `docker exec ... curl`). Every reply is JSON.

  /make?name=N&kind=hybrid|v2|v1&sizes=a.bin:5000000,b.bin:...&seed=1
        make files under /data/N and a .torrent of them in /share/N.torrent;
        seed them; reply with the magnet link
  /add?torrent=/share/N.torrent | /add?magnet=...   (save to /data)
  /status         every torrent: name, progress, state, peers, v1/v2 hashes
  /pause?name=N   /resume?name=N
  /connect?name=N&ip=A&port=P
  /trees?name=N   per file: leaf hashes held = SHA-256 of the blocks on disk,
                  and all marked verified (from the resume data)
  /log            alerts since the last call (hash failures, peer bans, ...)
  /peers?name=N   connected peers: ip, port, client, over uTP?, learned by PEX?
  /settings?k=v   apply libtorrent settings live (ints and true/false)
"""
import hashlib
import http.server
import json
import os
import random
import threading
import time
import urllib.parse

import libtorrent as lt

TRACKER = os.environ.get('TRACKER', 'http://10.77.0.10:6969/announce')
lock = threading.RLock()
ses = lt.session({
    'listen_interfaces': '0.0.0.0:6881',
    'enable_dht': False,
    'dht_bootstrap_nodes': '10.77.0.20:6881,10.77.0.21:6881',
    'enable_lsd': False,
    'enable_upnp': False,
    'enable_natpmp': False,
    'alert_mask': lt.alert.category_t.error_notification
    | lt.alert.category_t.peer_notification
    | lt.alert.category_t.status_notification
    | lt.alert.category_t.storage_notification,
})
handles = {}
log = []
resume = {}


def pump():
    while True:
        for a in ses.pop_alerts():
            if isinstance(a, lt.save_resume_data_alert):
                resume[a.handle.status().name] = lt.bdecode(lt.write_resume_data_buf(a.params))
                continue
            name = type(a).__name__
            if name in ('hash_failed_alert', 'peer_ban_alert', 'peer_error_alert', 'torrent_error_alert',
                        'file_error_alert', 'metadata_received_alert', 'torrent_finished_alert'):
                log.append(f'{name}: {a.message()}')
        time.sleep(0.2)


def make(q):
    name, kind = q['name'], q.get('kind', 'hybrid')
    rnd = random.Random(int(q.get('seed', '1')))
    root = os.path.join('/data', name)
    os.makedirs(root, exist_ok=True)
    for spec in q['sizes'].split(','):
        fname, size = spec.split(':')
        with open(os.path.join(root, fname), 'wb') as f:
            f.write(rnd.randbytes(int(size)))
    fs = lt.file_storage()
    lt.add_files(fs, root)
    flags = {'hybrid': 0, 'v2': lt.create_torrent.v2_only, 'v1': lt.create_torrent.v1_only}[kind]
    ct = lt.create_torrent(fs, int(q.get('piece', 256 * 1024)), flags=flags)
    if q.get('tracker', '1') == '1':
        ct.add_tracker(TRACKER)
    lt.set_piece_hashes(ct, '/data')
    path = f'/share/{name}.torrent'
    with open(path, 'wb') as f:
        f.write(lt.bencode(ct.generate()))
    ti = lt.torrent_info(path)
    # libtorrent reads a v2 torrent of a one-file folder as that file alone,
    # so it seeds from inside the folder (its own creator does not).
    fs = ti.files()
    real = [fs.file_path(i) for i in range(fs.num_files()) if not fs.file_flags(i) & lt.file_storage.flag_pad_file]
    lone = len(real) == 1 and '/' not in real[0]
    with lock:
        handles[name] = ses.add_torrent({'ti': ti, 'save_path': root if lone else '/data'})
    handles[name].force_dht_announce()
    return {'magnet': lt.make_magnet_uri(ti), 'torrent': path}


def add(q):
    if 'torrent' in q:
        atp = lt.add_torrent_params()
        atp.ti = lt.torrent_info(q['torrent'])
    else:
        atp = lt.parse_magnet_uri(q['magnet'])
    atp.save_path = '/data'
    h = ses.add_torrent(atp)
    with lock:
        handles[q.get('name') or h.status().name or str(len(handles))] = h
    return {'ok': True}


def status(_q):
    out = []
    with lock:
        for key, h in handles.items():
            s = h.status()
            ih = s.info_hashes
            out.append({
                'key': key, 'name': s.name, 'progress': s.progress, 'state': str(s.state),
                'seeding': s.is_seeding, 'peers': s.num_peers, 'known': s.list_peers,
                'candidates': s.connect_candidates, 'paused': bool(s.flags & lt.torrent_flags.paused),
                'v1': str(ih.v1) if ih.has_v1() else None, 'v2': str(ih.v2) if ih.has_v2() else None,
            })
    return out


def trees(q):
    h = handles[q['name']]
    name = h.status().name
    resume.pop(name, None)
    h.save_resume_data(lt.save_resume_flags_t.save_info_dict)
    deadline = time.time() + 20
    while name not in resume and time.time() < deadline:
        time.sleep(0.1)
    data = resume.get(name)
    if data is None:
        return {'error': 'no resume data'}
    ti = h.torrent_file()
    fs = ti.files()
    real = [i for i in range(fs.num_files()) if not fs.file_flags(i) & lt.file_storage.flag_pad_file]
    trees = [t for t in data.get(b'trees', []) if t.get(b'hashes')]
    out = {}
    for i, tree in zip(real, trees):
        with open(os.path.join('/data', fs.file_path(i)), 'rb') as f:
            body = f.read()
        leaves = b''.join(hashlib.sha256(body[k:k + 16384]).digest() for k in range(0, len(body), 16384))
        bits = tree.get(b'verified', b'')
        verified = bits.count(b'1') if set(bits) <= set(b'01') else sum(bin(b).count('1') for b in bits)
        out[fs.file_path(i)] = {'leaves_held': leaves in tree[b'hashes'], 'verified': verified,
                                'blocks': len(leaves) // 32}
    return out


def act(q, what):
    h = handles[q['name']]
    if what == 'pause':
        # Not auto-managed any more, or libtorrent's queue resumes it.
        h.unset_flags(lt.torrent_flags.auto_managed)
        h.pause()
    elif what == 'resume':
        h.resume()
    elif what == 'connect':
        h.connect_peer((q['ip'], int(q['port'])))
    return {'ok': True}


# peer_info.hpp has utp_socket as the flag after i2p_socket; the bindings
# leave it out.
UTP = int(lt.peer_info.i2p_socket) << 1


def peers(q):
    return [{'ip': p.ip[0], 'port': p.ip[1], 'client': p.client.decode('utf-8', 'replace')
             if isinstance(p.client, bytes) else p.client, 'utp': bool(int(p.flags) & UTP),
             'pex': bool(int(p.source) & int(lt.peer_info.pex))}
            for p in handles[q['name']].get_peer_info()]


def settings(q):
    ses.apply_settings({k: (v == 'true') if v in ('true', 'false') else int(v) if v.isdigit() else v
                        for k, v in q.items()})
    return {'ok': True}


def take_log(_q):
    global log
    out, log = log, []
    return out


ROUTES = {
    '/make': make, '/add': add, '/status': status, '/trees': trees, '/log': take_log,
    '/pause': lambda q: act(q, 'pause'), '/resume': lambda q: act(q, 'resume'),
    '/connect': lambda q: act(q, 'connect'), '/peers': peers, '/settings': settings,
}


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        url = urllib.parse.urlsplit(self.path)
        q = {k: v[0] for k, v in urllib.parse.parse_qs(url.query).items()}
        try:
            body = json.dumps(ROUTES[url.path](q)).encode()
            self.send_response(200)
        except Exception as e:  # the orchestrator shows it
            body = json.dumps({'error': f'{type(e).__name__}: {e}'}).encode()
            self.send_response(500)
        self.send_header('Content-Type', 'application/json')
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


threading.Thread(target=pump, daemon=True).start()
http.server.ThreadingHTTPServer(('127.0.0.1', 9000), Handler).serve_forever()
