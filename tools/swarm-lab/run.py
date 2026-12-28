"""Scenarios for the swarm lab - run through `lab.sh run [A..H]`, which resets
the swarm first. Talks to every client through `docker compose exec`, from the
`ctl` container for the web APIs. Prints PASS/FAIL per check and exits
non-zero on a FAIL."""
import json
import os
import shlex
import subprocess
import sys
import time
import urllib.parse

HERE = os.path.dirname(os.path.abspath(__file__))
NT = {'nt-pub': '10.77.0.40', 'nt-nat': '10.77.1.40'}
QBT = 'http://10.77.0.30:8080'
TRANS = 'http://10.77.0.31:9091/transmission/rpc'
DATA = {'seed-lt': '/data', 'leech-lt': '/data', 'qbt': '/downloads', 'trans': '/downloads/complete',
        'nt-pub': '/data', 'nt-nat': '/data'}
failures = []


def sh(service, *cmd, check=True):
    r = subprocess.run(['docker', 'compose', 'exec', '-T', service, *cmd], cwd=HERE, capture_output=True, text=True)
    if check and r.returncode:
        raise RuntimeError(f'{service} {cmd}: {r.stderr.strip()}')
    return r.stdout


def ctl(*curl):
    return sh('ctl', 'curl', '-sk', '--max-time', '30', *curl)


def check(ok, what):
    print(('PASS ' if ok else 'FAIL ') + what, flush=True)
    if not ok:
        failures.append(what)


def lt(service, path, **q):
    out = sh(service, 'curl', '-s', 'http://127.0.0.1:9000/' + path + '?' + urllib.parse.urlencode(q))
    return json.loads(out)


def nt_login():
    for ip in NT.values():
        ctl('-c', f'/tmp/ck-{ip}', '--form-string', 'username=lab', '--form-string', 'password=lab-password',
            f'https://{ip}:8080/api/v2/auth/login')


def nt(service, path, *curl):
    ip = NT[service]
    return ctl('-b', f'/tmp/ck-{ip}', *curl, f'https://{ip}:8080/api/v2/{path}')


def add(client, torrent=None, magnet=None):
    if client in NT:
        nt(client, 'torrents/add', *(['-F', f'torrents=@{torrent}'] if torrent else ['--form-string', f'urls={magnet}']))
    elif client == 'qbt':
        ctl(*(['-F', f'torrents=@{torrent}'] if torrent else ['--form-string', f'urls={magnet}']), QBT + '/api/v2/torrents/add')
    elif client == 'trans':
        trans('torrent-add', filename=torrent)
    else:
        lt(client, 'add', **({'torrent': torrent} if torrent else {'magnet': magnet}))


_trans_sid = ['']


def trans(method, **args):
    for _ in range(2):
        out = ctl('-i', '-H', f'X-Transmission-Session-Id: {_trans_sid[0]}', '--data-binary',
                  json.dumps({'method': method, 'arguments': args}), TRANS)
        head, _, body = out.partition('\n\n')
        if ' 409 ' in head.split('\n')[0]:
            _trans_sid[0] = [h.split(': ', 1)[1] for h in head.split('\n') if h.lower().startswith('x-transmission-session-id')][0]
            continue
        return json.loads(body)['arguments']
    raise RuntimeError('transmission: no session id')


def progress(client, name):
    """0..1, or None when the client does not have it."""
    if client in NT or client == 'qbt':
        rows = json.loads(nt(client, 'torrents/info') if client in NT else ctl(QBT + '/api/v2/torrents/info'))
        got = [r for r in rows if r['name'] == name]
        return got[0]['progress'] if got else None
    if client == 'trans':
        got = [t for t in trans('torrent-get', fields=['name', 'percentDone'])['torrents'] if t['name'] == name]
        return got[0]['percentDone'] if got else None
    got = [t for t in lt(client, 'status') if t['name'] == name]
    return got[0]['progress'] if got else None


STALL = 150  # seconds with no client's progress moving: report it and stop waiting


def wait_done(name, clients, limit=300, during=None):
    """Wait for every client to finish - or `limit` seconds, or `STALL`
    seconds in which nobody's progress moved (then say who the tracker holds,
    the usual reason: libtorrent will not re-ask for five minutes)."""
    start, last = time.time(), 0
    seen, moved = None, time.time()
    while True:
        p = {c: progress(c, name) for c in clients}
        if during:
            during(p)
        if all(v is not None and v >= 1 for v in p.values()):
            print(f'  {name}: all complete in {time.time() - start:.0f}s', flush=True)
            return True
        if p != seen:
            seen, moved = p, time.time()
        if time.time() - start > limit:
            print(f'  {name}: timed out: {p}', flush=True)
            return False
        if time.time() - moved > STALL:
            print(f'  {name}: STALLED - no progress for {STALL}s: {p}; the tracker holds {tracker_holds(name) or 'nobody'}', flush=True)
            return False
        if time.time() - last > 10:
            last = time.time()
            print('  ' + name + ' ' + ' '.join(f'{c}={"-" if v is None else f"{v:.0%}"}' for c, v in p.items()), flush=True)
        time.sleep(2)


def sums(client, name, files, flat=False):
    folder = DATA[client] if flat and client != 'seed-lt' else f'{DATA[client]}/{name}'
    paths = [f'{folder}/{f}' for f in files]
    out = sh(client, 'sha256sum', *paths, check=False)
    return {line.split()[1].rsplit('/', 1)[1]: line.split()[0] for line in out.splitlines() if line.strip()}


def same_bytes(name, files, clients, flat=False):
    want = sums('seed-lt', name, files)
    for c in clients:
        check(len(want) == len(files) and sums(c, name, files, flat) == want,
              f'{name}: {c} has the same {len(files)} files as the seed' + (', straight in its folder' if flat else ''))


def nt_layers(client, name):
    """Does NanoTorrent's stored copy of the torrent now carry piece layers?"""
    out = sh(client, 'sh', '-c', 'for f in /nt/session/*.torrent; do grep -c -a "piece layers" "$f" >/dev/null && echo "$f"; done', check=False)
    return out.strip()


def nt_log(client, pattern):
    return sh(client, 'sh', '-c', f'cat /nt/logs/*.log 2>/dev/null | grep -a -c -E {shlex.quote(pattern)}', check=False).strip()


def make(name, kind, sizes, piece=256 * 1024, seed=1, tracker=True):
    r = lt('seed-lt', 'make', name=name, kind=kind, sizes=','.join(f'{k}:{v}' for k, v in sizes.items()),
           piece=piece, seed=seed, tracker='1' if tracker else '0')
    assert 'magnet' in r, r
    if tracker:
        # The seed's first announce, in before anyone asks: libtorrent clients
        # given nobody wait five minutes before asking again.
        until = time.time() + 30
        while '10.77.0.20' not in tracker_holds(name) and time.time() < until:
            time.sleep(1)
    return r


def tracker_holds(name):
    """The addresses the tracker has for torrent `name` (by the seed's hash
    for it; the tracker keys on the 20 bytes each client announces)."""
    rows = [t for t in lt('seed-lt', 'status') if t['key'] == name]
    ih = rows and (rows[0]['v1'] or (rows[0]['v2'] or '')[:40])
    if not ih:
        return []
    return ctl(f'http://10.77.0.10:6969/swarm?hash={ih}').split()


def nt_set(client, **settings):
    """Change NanoTorrent settings and apply them live - the rebuild Preferences
    does - through its own web API."""
    url = f'https://{NT[client]}:8080/api/settings'
    for name, value in settings.items():
        out = ctl('-u', 'lab:lab-password', '-H', 'Content-Type: application/json', '--data-binary',
                  json.dumps({'name': name.replace('_', '-'), 'value': value}), url)
        assert '"name"' in out, out
    ctl('-u', 'lab:lab-password', '-X', 'POST', url + '/apply')
    time.sleep(8)


def nt_hash(client, name):
    return [r['hash'] for r in json.loads(nt(client, 'torrents/info')) if r['name'] == name][0]


def slow(client, rate):
    sh(client, 'sh', '-c', f'tc qdisc change dev eth0 root netem delay 25ms 10ms distribution normal loss 0.3% rate {rate}')


def hub(*ips):
    path = os.path.join(HERE, 'share', 'hub')
    if ips:
        with open(path, 'w') as f:
            f.write('\n'.join(ips) + '\n')
    elif os.path.exists(path):
        os.remove(path)


def qbt_peers(name):
    rows = json.loads(ctl(QBT + '/api/v2/torrents/info'))
    h = [r['hash'] for r in rows if r['name'] == name]
    if not h:
        return []
    return [k.rsplit(':', 1)[0] for k in json.loads(ctl(f'{QBT}/api/v2/sync/torrentPeers?hash={h[0]}')).get('peers', {})]


def lt_trees_ok(client, name):
    t = lt(client, 'trees', name=name)
    ok = bool(t) and 'error' not in t and all(f['leaves_held'] and f['verified'] == f['blocks'] for f in t.values())
    check(ok, f'{name}: {client} holds every file\'s block hashes, all verified against the data ({t})')


# --------------------------------------------------------------------------
def scenario_a():
    """A hybrid by magnet into a mixed swarm: libtorrent 2.0.11 seeds; qBittorrent
    (libtorrent 2.1), Transmission (v1 only), another libtorrent and two
    NanoTorrents - one behind NAT - download, and the seed drops out midway."""
    print('== A: hybrid magnet, mixed swarm, NAT, seed churn', flush=True)
    files = {'a.bin': 23_000_017, 'b.bin': 9_437_184, 'c.bin': 777_777}
    r = make('hyb', 'hybrid', files)
    magnet = r['magnet']
    btih_only = '&'.join(p for p in magnet.split('&') if 'btmh' not in p)
    check('btih' in magnet and 'btmh' in magnet, 'hyb: the magnet carries both hashes')
    add('qbt', torrent='/share/hyb.torrent')
    add('trans', torrent='/share/hyb.torrent')
    add('leech-lt', torrent='/share/hyb.torrent')
    add('nt-pub', magnet=btih_only)
    add('nt-nat', magnet=magnet)
    churned = []

    def churn(p):
        if not churned and any(v and v > 0.25 for v in p.values()):
            churned.append(time.time())
            print('  seed-lt pauses for 20 s', flush=True)
            lt('seed-lt', 'pause', name='hyb')
        elif len(churned) == 1 and time.time() - churned[0] > 20:
            churned.append(time.time())
            lt('seed-lt', 'resume', name='hyb')
            print('  seed-lt back', flush=True)

    check(wait_done('hyb', ['qbt', 'trans', 'leech-lt', 'nt-pub', 'nt-nat'], during=churn), 'hyb: everyone completes')
    lt('seed-lt', 'resume', name='hyb')
    same_bytes('hyb', list(files), ['qbt', 'trans', 'leech-lt', 'nt-pub', 'nt-nat'])
    time.sleep(5)
    for c in NT:
        check(bool(nt_layers(c, 'hyb')), f'hyb: {c} fetched the piece layers and kept them in its stored torrent')
    lt_trees_ok('leech-lt', 'hyb')
    log = subprocess.run(['docker', 'compose', 'logs', 'tracker'], cwd=HERE, capture_output=True, text=True).stdout
    check("('10.77.0.2', 6881)" in log and '10.77.1.40' not in log,
          'nat: the tracker only ever saw nt-nat as the router\'s address, as on the internet')


def scenario_b():
    """v2 only: no v1 hash at all. Transmission cannot take part."""
    print('== B: v2-only torrent and magnet', flush=True)
    files = {'x.bin': 12_582_912, 'y.bin': 5_000_000}
    r = make('v2o', 'v2', files, piece=512 * 1024, seed=2)
    check('btmh' in r['magnet'] and 'btih' not in r['magnet'], 'v2o: the magnet is v2 only')
    add('qbt', torrent='/share/v2o.torrent')
    add('leech-lt', magnet=r['magnet'])
    add('nt-pub', torrent='/share/v2o.torrent')
    add('nt-nat', magnet=r['magnet'])
    check(wait_done('v2o', ['qbt', 'leech-lt', 'nt-pub', 'nt-nat']), 'v2o: everyone completes')
    same_bytes('v2o', list(files), ['qbt', 'leech-lt', 'nt-pub', 'nt-nat'])
    lt_trees_ok('leech-lt', 'v2o')

    # A v2-only torrent of a folder with one file: libtorrent, and so
    # qBittorrent, read it as that file alone; NanoTorrent must agree.
    one = {'only.bin': 3_000_000}
    r = make('v2one', 'v2', one, seed=6)
    add('qbt', torrent='/share/v2one.torrent')
    add('nt-pub', torrent='/share/v2one.torrent')
    add('nt-nat', magnet=r['magnet'])
    check(wait_done('only.bin', ['qbt', 'nt-pub', 'nt-nat']), 'v2one: everyone completes, all calling it only.bin')
    same_bytes('v2one', list(one), ['qbt', 'nt-pub', 'nt-nat'], flat=True)


def scenario_c():
    """Plain v1, everyone, the seed leaves once one leecher has it all."""
    print('== C: v1 torrent, seed leaves early', flush=True)
    files = {'one.iso': 31_457_280}
    r = make('v1o', 'v1', files, piece=1024 * 1024, seed=3)
    for c in ['qbt', 'trans', 'leech-lt', 'nt-pub']:
        add(c, torrent='/share/v1o.torrent')
    add('nt-nat', magnet=r['magnet'])
    gone = []

    def leave(p):
        if not gone and any(v and v >= 1 for v in p.values()):
            gone.append(1)
            print('  someone has it all; seed-lt leaves', flush=True)
            lt('seed-lt', 'pause', name='v1o')

    check(wait_done('v1o', ['qbt', 'trans', 'leech-lt', 'nt-pub', 'nt-nat'], during=leave), 'v1o: everyone completes')
    same_bytes('v1o', list(files), ['qbt', 'trans', 'leech-lt', 'nt-pub', 'nt-nat'])


def scenario_d():
    """A peer sends bad blocks, in a v2-only torrent - the only kind where
    libtorrent asks for block hashes on a failed piece (torrent.cpp:
    `!has_v1()`); on a hybrid it blames every peer in the piece instead.
    The bad peer is nt-nat, whose disk goes bad behind its back; the good one
    nt-pub, on a slow link so nt-nat supplies blocks too. libtorrent should
    ask for the block hashes, get them from nt-pub - nt-nat must refuse, its
    data no longer matching - and ban nt-nat alone."""
    print('== D: a corrupt peer, found with block hashes from NanoTorrent', flush=True)
    files = {'big.bin': 8 * 1024 * 1024, 'side.bin': 100_000}
    make('bad', 'v2', files, piece=1024 * 1024, seed=4)
    add('nt-pub', torrent='/share/bad.torrent')
    add('nt-nat', torrent='/share/bad.torrent')
    check(wait_done('bad', ['nt-pub', 'nt-nat']), 'bad: nt-pub and nt-nat have it')
    lt('seed-lt', 'pause', name='bad')
    # One byte flipped in every 16 KiB block.
    sh('nt-nat', 'python3', '-c', '''
p = "/data/bad/big.bin"
with open(p, "r+b") as f:
    f.seek(0, 2); size = f.tell()
    for off in range(100, size, 16384):
        f.seek(off); b = f.read(1); f.seek(off); f.write(bytes([b[0] ^ 0xFF]))
''')
    slow('nt-pub', '1mbit')
    asked = r'received: HashRequest.*base_layer: 0,'
    answered = r'about to send: (Message\()?Hashes\(.*base_layer: 0,'
    refused = r'about to send: (Message\()?HashReject\(.*base_layer: 0,'
    before = {c: [int(nt_log(c, x) or 0) for x in (asked, answered, refused)] for c in NT}
    lt('leech-lt', 'log')
    add('leech-lt', torrent='/share/bad.torrent')
    # nt-nat is behind NAT: libtorrent cannot reach it, so it has to learn of
    # libtorrent from the tracker and connect out - now, not at its next
    # scheduled announce, by which time nt-pub alone would have served it all.
    time.sleep(3)
    nt('nt-nat', 'torrents/reannounce', '--form-string', 'hashes=' + nt_hash('nt-nat', 'bad'))
    done = wait_done('bad', ['leech-lt'], limit=240)
    slow('nt-pub', '40mbit')
    events = lt('leech-lt', 'log')
    fails = [e for e in events if e.startswith('hash_failed')]
    bans = [e for e in events if e.startswith('peer_ban')]
    print(f'  leech-lt: {len(fails)} hash failures, {len(bans)} bans', flush=True)
    for e in fails[:2] + bans[:3]:
        print('   ', e[:160])
    delta = {}
    for c in NT:
        now = [int(nt_log(c, x) or 0) for x in (asked, answered, refused)]
        delta[c] = [a - b for a, b in zip(now, before[c])]
        print(f'  {c}: block-hash requests received {delta[c][0]}, answered {delta[c][1]}, refused {delta[c][2]}')
    warned = nt_log('nt-nat', 'no longer matches its hash')
    print(f'  nt-nat warned "no longer matches its hash" {warned} times', flush=True)
    check(done, 'bad: libtorrent still completes')
    same_bytes('bad', list(files), ['leech-lt'])
    check(len(fails) > 0, 'bad: libtorrent noticed the corrupt pieces')
    check(delta['nt-pub'][1] > 0, 'bad: libtorrent got block hashes from nt-pub')
    check(delta['nt-nat'][1] == 0, 'bad: nt-nat answered no block-hash request from its bad data')
    check(any('10.77.0.2:' in b for b in bans) and not any('10.77.0.40' in b for b in bans),
          'bad: libtorrent banned nt-nat (seen as the router) and not nt-pub')


def scenario_e():
    """Required encryption, switched on while running, as Preferences does it.
    A plaintext-only libtorrent must then be refused; qBittorrent requiring
    encryption too gets it; and the plaintext peer, allowed to encrypt,
    gets it after all."""
    print('== E: required encryption, applied live', flush=True)
    files = {'enc.bin': 6_000_000}
    make('enc', 'v1', files, seed=5)
    add('nt-pub', torrent='/share/enc.torrent')
    check(wait_done('enc', ['nt-pub']), 'enc: nt-pub has it')
    lt('seed-lt', 'pause', name='enc')
    nt_set('nt-pub', encrypt_incoming='true', encrypt_outgoing='true')
    check(json.loads(nt('nt-pub', 'app/preferences'))['encryption'] == 1, 'enc: nt-pub now requires encryption')
    lt('leech-lt', 'settings', out_enc_policy='2', in_enc_policy='2')  # 2: plaintext only
    add('leech-lt', torrent='/share/enc.torrent')
    check(not wait_done('enc', ['leech-lt'], limit=45) and not progress('leech-lt', 'enc'),
          'enc: a plaintext-only peer gets nothing from it')
    ctl('--form-string', 'json={"encryption":1}', QBT + '/api/v2/app/setPreferences')
    add('qbt', torrent='/share/enc.torrent')
    check(wait_done('enc', ['qbt'], limit=180), 'enc: qBittorrent, requiring encryption too, downloads it')
    lt('leech-lt', 'settings', out_enc_policy='1', in_enc_policy='1')  # 1: either
    check(wait_done('enc', ['leech-lt'], limit=180), 'enc: the libtorrent peer gets it once it may encrypt')
    same_bytes('enc', list(files), ['qbt', 'leech-lt'])
    ctl('--form-string', 'json={"encryption":0}', QBT + '/api/v2/app/setPreferences')
    nt_set('nt-pub', encrypt_incoming='false', encrypt_outgoing='false')


def scenario_f():
    """uTP, switched on live: a libtorrent that speaks uTP only downloads from
    the NanoTorrents - nt-pub taking it in, nt-nat reaching out through NAT."""
    print('== F: uTP only', flush=True)
    files = {'utp.bin': 8_000_000}
    for c in NT:
        nt_set(c, utp='true')
    make('utp', 'v1', files, seed=7)
    add('nt-pub', torrent='/share/utp.torrent')
    check(wait_done('utp', ['nt-pub']), 'utp: nt-pub has it')
    lt('seed-lt', 'pause', name='utp')
    # TCP refused at its firewall, and none of its own: a peer only uTP
    # reaches. (libtorrent's own enable_incoming_tcp=false accepts and then
    # drops, which a connecting client sees as TCP working.)
    lt('leech-lt', 'settings', enable_outgoing_tcp='false')
    reject = ['INPUT', '-p', 'tcp', '--dport', '6881', '-j', 'REJECT', '--reject-with', 'tcp-reset']
    sh('leech-lt', 'iptables', '-A', *reject)
    add('leech-lt', torrent='/share/utp.torrent')
    seen = {}

    def watch(_p):
        for peer in lt('leech-lt', 'peers', name='utp'):
            seen[peer['ip']] = peer
    check(wait_done('utp', ['leech-lt'], limit=240, during=watch), 'utp: the uTP-only libtorrent completes')
    # nt-pub steps out, so nt-nat's one source is the uTP-only libtorrent.
    nt('nt-pub', 'torrents/stop', '--form-string', 'hashes=' + nt_hash('nt-pub', 'utp'))
    add('nt-nat', torrent='/share/utp.torrent')
    check(wait_done('utp', ['nt-nat'], limit=240, during=watch), 'utp: nt-nat completes')
    print('  leech-lt saw: ' + ', '.join(f"{ip} ({p['client']}, {'uTP' if p['utp'] else 'TCP'})" for ip, p in seen.items()))
    check(seen.get('10.77.0.40', {}).get('utp') is True, 'utp: nt-pub served it over uTP')
    check(seen.get('10.77.0.2', {}).get('utp') is True, 'utp: nt-nat connected out over uTP, through the NAT')
    same_bytes('utp', list(files), ['leech-lt', 'nt-nat'])
    sh('leech-lt', 'iptables', '-D', *reject)
    lt('leech-lt', 'settings', enable_outgoing_tcp='true')
    for c in NT:
        nt_set(c, utp='false')


def scenario_g():
    """PEX both ways. The tracker hands out one hub address only, so everyone
    else is found through PEX: first from a libtorrent hub (NanoTorrent
    taking PEX in), then from NanoTorrent as the hub (sending it)."""
    print('== G: peer exchange', flush=True)
    files = {'pex.bin': 8_000_000}
    hub('10.77.0.20')
    make('pex1', 'v1', files, seed=8)
    slow('seed-lt', '2mbit')
    # Whom the seed's PEX names depends on who reached it first, so: nt-nat,
    # which nobody can dial, reaching either of the others at all.
    seen_q, seen_l = set(), set()
    def watch1(_p):
        seen_q.update(qbt_peers('pex1'))
        seen_l.update(peer['ip'] for peer in lt('leech-lt', 'peers', name='pex1'))
    for c in ['qbt', 'leech-lt', 'nt-pub', 'nt-nat']:
        add(c, torrent='/share/pex1.torrent')
    check(wait_done('pex1', ['qbt', 'leech-lt', 'nt-pub', 'nt-nat'], limit=400, during=watch1),
          'pex1: everyone completes')
    slow('seed-lt', '40mbit')
    print('  qBittorrent saw: ' + ', '.join(sorted(seen_q)))
    print('  leech-lt saw: ' + ', '.join(sorted(seen_l)))
    check('10.77.0.2' in seen_q | seen_l,
          'pex1: nt-nat, given only the seed, reached a leech - an address only PEX gave it')

    hub('10.77.0.20', '10.77.0.40')
    make('pex2', 'v1', files, seed=9)
    add('nt-pub', torrent='/share/pex2.torrent')
    check(wait_done('pex2', ['nt-pub']), 'pex2: nt-pub has it')
    lt('seed-lt', 'pause', name='pex2')
    hub('10.77.0.40')
    slow('nt-pub', '1mbit')
    seen_l = {}

    def watch(_p):
        for peer in lt('leech-lt', 'peers', name='pex2'):
            seen_l[peer['ip']] = peer
        st = [t for t in lt('leech-lt', 'status') if t['key'] == 'pex2']
        if st and time.time() - watch.last > 15:
            watch.last = time.time()
            print(f"  leech-lt: connected {st[0]['peers']}, knows {st[0]['known']}, could dial {st[0]['candidates']}")
    watch.last = 0
    add('qbt', torrent='/share/pex2.torrent')
    add('leech-lt', torrent='/share/pex2.torrent')
    check(wait_done('pex2', ['qbt', 'leech-lt'], limit=400, during=watch), 'pex2: both complete')
    slow('nt-pub', '40mbit')
    hub()
    print('  leech-lt saw: ' + ', '.join(f"{ip}{' (pex)' if p['pex'] else ''}" for ip, p in seen_l.items()))
    check('10.77.0.30' in seen_l, 'pex2: libtorrent and qBittorrent found each other through nt-pub\'s PEX')
    same_bytes('pex2', list(files), ['qbt', 'leech-lt'])


def scenario_h():
    """DHT, switched on live, bootstrapped inside the lab
    (NANOTORRENT_DHT_BOOTSTRAP), and a torrent no tracker knows."""
    print('== H: DHT, trackerless', flush=True)
    # The libtorrent nodes first, so they already know each other when the
    # NanoTorrents' bootstrap asks them: librqbit's DHT keeps only the nodes
    # an answer names, never the bootstrap node itself, so one that answers
    # knowing nobody leaves its table empty - and the bootstrap, answered,
    # is not retried.
    for c in ['seed-lt', 'leech-lt']:
        lt(c, 'settings', enable_dht='true')
    ctl('--form-string', 'json={"dht":true,"dht_bootstrap_nodes":"10.77.0.20:6881,10.77.0.21:6881"}',
        QBT + '/api/v2/app/setPreferences')
    time.sleep(15)
    for c in NT:
        nt_set(c, dht='true')
    time.sleep(20)
    for ip in NT.values():
        info = json.loads(ctl('-b', f'/tmp/ck-{ip}', f'https://{ip}:8080/api/v2/transfer/info'))
        print(f'  {ip}: {info["dht_nodes"]} DHT nodes', flush=True)
    files = {'dht.bin': 5_000_000}
    r = make('dht', 'v1', files, seed=10, tracker=False)
    check('tr=' not in r['magnet'], 'dht: the magnet names no tracker')
    time.sleep(15)
    for c in ['qbt', 'leech-lt', 'nt-pub', 'nt-nat']:
        add(c, magnet=r['magnet'])
    check(wait_done('dht', ['qbt', 'leech-lt', 'nt-pub', 'nt-nat'], limit=400), 'dht: everyone finds the swarm and completes')
    same_bytes('dht', list(files), ['qbt', 'leech-lt', 'nt-pub', 'nt-nat'])
    ih = r['magnet'].split('btih:')[1][:12].lower()
    log = subprocess.run(['docker', 'compose', 'logs', 'tracker'], cwd=HERE, capture_output=True, text=True).stdout
    check(ih not in log, 'dht: the tracker never heard of it')


def igd():
    """What the router's gateway (igd.py) has mapped, and every request."""
    return json.loads(sh('router', 'curl', '-s', 'http://10.77.1.2:5000/mappings'))


def igd_mode(via):
    """Have the router speak only `via` (upnp, igdv2, natpmp or pcp), with nothing mapped."""
    assert sh('router', 'curl', '-s', '--data-binary', via, 'http://10.77.1.2:5000/mode').strip() == via


PROBES = {
    # A new TCP connection.
    'tcp': "s = socket.create_connection((HOST, PORT), 4); print('open')",
    # A uTP SYN (BEP 29): type 4, version 1; a listener answers ST_STATE (type 2).
    'utp': "print('open' if ask(struct.pack('>BBHIIIHH', 0x41, 0, 4321, 0, 0, 1 << 20, 1, 0))[0] >> 4 == 2 else 'odd')",
    # A DHT ping (BEP 5); a node answers with y=r.
    'dht': "print('open' if b'1:y1:r' in ask(b'd1:ad2:id20:abcdefghij0123456789e1:q4:ping1:t2:aa1:y1:qe') else 'odd')",
}

# A datagram can be lost - the links drop 0.3% - so a UDP probe asks three
# times; a port that is really closed stays silent to all three.
ASK = """
def ask(data):
    s = socket.socket(socket.AF_INET6 if ':' in HOST else socket.AF_INET, socket.SOCK_DGRAM)
    s.settimeout(2)
    for _ in range(3):
        s.sendto(data, (HOST, PORT))
        try:
            return s.recv(2048)
        except socket.timeout:
            pass
    raise OSError('no answer')
"""

# nt-nat's own IPv6 address: over IPv6 there is no NAT, so a peer outside
# connects to it directly - through the router's firewall.
NAT6 = 'fd77:1::40'


def router_open(kind, port=6881, host='10.77.0.2'):
    """Whether a new connection (TCP), or datagram (uTP, DHT), from the wan to
    `host`'s `port` reaches something that answers: the router's address over
    IPv4, nt-nat's own over IPv6. Always from a fresh source port, so nothing
    an earlier flow left in the router's tables can let it in - only a
    forward or an opened firewall."""
    probe = (f"import socket, struct\nHOST = {host!r}\nPORT = {port}\n{ASK}\n"
             f"try:\n {PROBES[kind]}\nexcept OSError:\n print('closed')")
    return sh('leech-lt', 'python3', '-c', probe).strip() == 'open'


def scenario_u():
    """Port mapping, switched on live, against a router speaking UPnP, then
    UPnP as an IGDv2 router, then NAT-PMP only, then PCP only: nt-nat, behind
    the router, asks it to forward
    TCP and UDP on its port, and UDP on its DHT's; a peer on the wan can then
    reach all three. With UPnP, peers that can only connect in - never be
    connected to - download from it over TCP and over uTP. Switched off, the
    router is not asked again and the ports close: at the end of the UPnP
    lease, at once for NAT-PMP and PCP, which delete their mappings.

    Over IPv6 nt-nat has an address of its own and the router only a
    firewall: closed to it throughout, except while the PCP router, or the
    IGDv2 router's IPv6 firewall service, has opened it."""
    # leech-lt reaches the lan's IPv6 addresses through the router, as the
    # internet reaches a home network's.
    sh('leech-lt', 'ip', '-6', 'route', 'replace', 'fd77:1::/64', 'via', 'fd77::2')
    nt_set('nt-nat', utp='true', dht='true')
    try:
        for via in ['upnp', 'igdv2', 'natpmp', 'pcp']:
            port_mapping(via)
    finally:
        igd_mode('upnp')
        nt_set('nt-nat', upnp='false', utp='false', dht='false')


def port_mapping(via):
    print(f'== U: {via} through the router', flush=True)
    igd_mode(via)
    mine = lambda m: m.get('client') == '10.77.1.40' and m.get('via') == via  # noqa: E731
    check(not router_open('tcp') and not router_open('utp'), f'{via}: with it off, the router keeps 6881 closed')
    check(not router_open('tcp', host=NAT6) and not router_open('utp', host=NAT6),
          f'{via}: ... and its firewall keeps nt-nat closed over IPv6')
    check(not any(mine(r) for r in igd()['requests']), f'{via}: with it off, nt-nat never asks the router')

    nt_set('nt-nat', upnp='true')
    on = time.time()
    until, mapped = on + 60, []
    while len(mapped) < 3 and time.time() < until:
        mapped = [m for m in igd()['active'] if mine(m)]
        time.sleep(2)
    print(f'  router maps: {[(m["proto"], m["ext"]) for m in mapped]} after {time.time() - on:.0f}s', flush=True)
    has = lambda proto, port: any(m['proto'] == proto and m['ext'] == port == m['port'] for m in mapped)  # noqa: E731
    check(has('TCP', 6881), f'{via}: nt-nat has the router forward TCP 6881 to it')
    check(has('UDP', 6881), f'{via}: ... and UDP 6881, for uTP')
    dht = [m['ext'] for m in mapped if m['proto'] == 'UDP' and m['ext'] != 6881]
    check(len(dht) == 1, f'{via}: ... and UDP on its DHT port')
    check(router_open('tcp'), f'{via}: a new TCP connection from the wan now gets in')
    check(router_open('utp'), f'{via}: a uTP SYN from the wan is answered')
    check(bool(dht) and router_open('dht', dht[0]), f'{via}: a DHT ping from the wan is answered')
    # Which routers open the IPv6 firewall, and under what name igd.py logs it.
    via6 = {'pcp': 'pcp6', 'igdv2': 'igdv2-6'}.get(via)
    mine6 = lambda m: m.get('client') == NAT6 and m.get('via') == via6  # noqa: E731
    if via6:
        until, opened = time.time() + 60, []
        while len(opened) < 3 and time.time() < until:
            opened = [m for m in igd()['active'] if mine6(m)]
            time.sleep(2)
        print(f'  router opens over IPv6: {[(m["proto"], m["port"]) for m in opened]}', flush=True)
        check({(m['proto'], m['port']) for m in opened} == {('TCP', 6881), ('UDP', 6881), ('UDP', dht[0] if dht else 0)},
              f'{via}: over IPv6 the router opens TCP and UDP 6881 and the DHT port to nt-nat')
        check(router_open('tcp', host=NAT6), f'{via}: a new TCP connection over IPv6 now gets in')
        check(router_open('utp', host=NAT6), f'{via}: a uTP SYN over IPv6 is answered')
        check(bool(dht) and router_open('dht', dht[0], host=NAT6), f'{via}: a DHT ping over IPv6 is answered')
    else:
        check(not router_open('tcp', host=NAT6), f'{via}: over IPv6 nt-nat stays closed - no IPv6 firewall service')
    if via == 'igdv2':
        reqs = igd()['requests']
        check(not any(r.get('refused') == 401 for r in reqs),
              'igdv2: every port-mapping request named WANIPConnection:2, the version the router listed')
        asked = {r['from'] for r in reqs if r.get('via') == 'igdv2-6' and r.get('action') == 'AddPinhole'}
        check(asked == {NAT6}, f'igdv2: pinholes asked for over IPv6, from the address opened ({asked})')
    if via == 'upnp':
        named = {r.get('description') for r in igd()['requests'] if mine(r)}
        check(named == {'NanoTorrent'}, f'upnp: the mappings are named NanoTorrent ({named})')
        transfers_through_the_router()

    nt_set('nt-nat', upnp='false')
    off = time.time()
    # The UPnP lease is 60 s and igd.py expires it within 2 s of that;
    # NAT-PMP and PCP are deleted as the session stops.
    upnp = via in ('upnp', 'igdv2')
    until = off + (90 if upnp else 30)
    while any(mine(m) for m in igd()['active']) and time.time() < until:
        time.sleep(3)
    print(f'  mappings gone {time.time() - off:.0f}s after switching off', flush=True)
    check(not any(mine(r) and r['t'] > off and r.get('lease') for r in igd()['requests']),
          f'{via}: switched off, nt-nat does not renew the mappings')
    if not upnp:
        gone = {(r['proto'], r['ext']) for r in igd()['requests'] if mine(r) and r['t'] > off - 10 and not r['lease']}
        check(len(gone) == 3, f'{via}: ... and deletes all three ({sorted(gone)})')
    check(not router_open('tcp') and not router_open('utp') and not (dht and router_open('dht', dht[0])),
          f'{via}: ... and the router closes them all')
    if via6:
        gone6 = {(r['proto'], r['port']) for r in igd()['requests']
                 if mine6(r) and r['t'] > off - 10 and r.get('lease') == 0 and not r.get('refused')}
        check(len(gone6) == 3, f'{via}: ... deletes them over IPv6 too ({sorted(gone6)})')
        check(not any(mine6(m) for m in igd()['active']), f'{via}: ... and nothing is left open over IPv6')
        check(not router_open('tcp', host=NAT6) and not router_open('utp', host=NAT6),
              f'{via}: ... and the firewall is closed again')


def transfers_through_the_router():
    # leech-lt refuses connections it did not start - TCP outright, uTP by
    # dropping every SYN that arrives - so nt-nat cannot connect out to it:
    # each transfer below happens only if leech-lt can connect in, through
    # the mappings. Matched on the packet, not with conntrack's NEW: earlier
    # scenarios leave a live UDP flow between the two 6881s, and nt-nat's SYN
    # rides it as ESTABLISHED.
    blocks = [['INPUT', '-p', 'tcp', '--dport', '6881', '-j', 'REJECT', '--reject-with', 'tcp-reset'],
              ['INPUT', '-p', 'udp', '--dport', '6881', '-m', 'u32', '--u32', '0>>22&0x3C@8>>24=0x41', '-j', 'DROP']]
    for b in blocks:
        sh('leech-lt', 'iptables', '-A', *b)
    try:
        for name, tcp, seed in [('upnp', True, 11), ('upnpu', False, 12)]:
            files = {f'{name}.bin': 5_000_000}
            make(name, 'v1', files, seed=seed)
            add('nt-nat', torrent=f'/share/{name}.torrent')
            check(wait_done(name, ['nt-nat']), f'{name}: nt-nat has it')
            lt('seed-lt', 'pause', name=name)
            # One transport per leg: libtorrent left to choose prefers uTP.
            lt('leech-lt', 'settings', enable_outgoing_tcp='true' if tcp else 'false',
               enable_outgoing_utp='false' if tcp else 'true')
            seen = {}

            def watch(_p, name=name, seen=seen):
                for peer in lt('leech-lt', 'peers', name=name):
                    seen[peer['ip']] = peer
            add('leech-lt', torrent=f'/share/{name}.torrent')
            over = 'TCP only' if tcp else 'uTP only'
            check(wait_done(name, ['leech-lt'], limit=240, during=watch),
                  f'{name}: a wan peer that only connects in downloads from nt-nat ({over})')
            kinds = [f"{ip} ({'uTP' if p['utp'] else 'TCP'})" for ip, p in seen.items()]
            print('  leech-lt saw: ' + ', '.join(kinds), flush=True)
            via = seen.get('10.77.0.2')
            check(bool(via) and via['utp'] is not tcp, f"{name}: ... at the router's address, over {over}")
            same_bytes(name, list(files), ['nt-nat', 'leech-lt'])
    finally:
        for b in blocks:
            sh('leech-lt', 'iptables', '-D', *b)
        lt('leech-lt', 'settings', enable_outgoing_tcp='true', enable_outgoing_utp='true')


SCENARIOS = {'A': scenario_a, 'B': scenario_b, 'C': scenario_c, 'D': scenario_d, 'E': scenario_e,
             'F': scenario_f, 'G': scenario_g, 'H': scenario_h, 'U': scenario_u}

if __name__ == '__main__':
    nt_login()
    for key in (sys.argv[1:] or list(SCENARIOS)):
        try:
            SCENARIOS[key]()
        except Exception as e:  # report and go on to the next one
            check(False, f'scenario {key} raised {type(e).__name__}: {e}')
        finally:  # a scenario that failed halfway leaves no slow link or hub behind
            hub()
            for c in ['seed-lt', 'nt-pub']:
                slow(c, '40mbit')
    print(f'\n{len(failures)} failed' + (':\n  ' + '\n  '.join(failures) if failures else ''), flush=True)
    sys.exit(1 if failures else 0)
