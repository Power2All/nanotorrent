"""A minimal HTTP tracker for the lab: every peer that announces an info hash
is handed every other peer of that hash, at the address the announce came
from - so a peer behind the NAT router shows up at the router's address, as
on the internet - and the port it announced. Compact replies.

While /share/hub exists, it hands out only the addresses listed in it (one
IP a line): everyone else has to find the rest of the swarm by PEX."""
import os
import http.server
import socketserver
import threading
import urllib.parse

swarms = {}
lock = threading.Lock()


def bencode(v):
    if isinstance(v, int):
        return b'i%de' % v
    if isinstance(v, bytes):
        return b'%d:%s' % (len(v), v)
    if isinstance(v, str):
        return bencode(v.encode())
    if isinstance(v, list):
        return b'l' + b''.join(bencode(x) for x in v) + b'e'
    if isinstance(v, dict):
        return b'd' + b''.join(bencode(k) + bencode(v[k]) for k in sorted(v)) + b'e'
    raise TypeError(v)


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        url = urllib.parse.urlsplit(self.path)
        if url.path == '/swarm':
            # For the lab's own waits: who the tracker holds for a hash (hex).
            ih = bytes.fromhex(urllib.parse.parse_qs(url.query)['hash'][0])
            with lock:
                body = ' '.join(ip for ip, _ in swarms.get(ih, ())).encode()
            self.send_response(200)
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        if url.path != '/announce':
            self.send_error(404)
            return
        q = urllib.parse.parse_qs(url.query, keep_blank_values=True, encoding='latin-1')
        try:
            ih = q['info_hash'][0].encode('latin-1')
            port = int(q['port'][0])
        except (KeyError, ValueError):
            self.send_error(400)
            return
        me = (self.client_address[0], port)
        stopped = q.get('event', [''])[0] == 'stopped'
        with lock:
            peers = swarms.setdefault(ih, set())
            peers.discard(me) if stopped else peers.add(me)
            others = [p for p in peers if p != me]
        if os.path.exists('/share/hub'):
            with open('/share/hub') as f:
                hub = set(f.read().split())
            others = [p for p in others if p[0] in hub]
        compact = b''.join(
            bytes(int(x) for x in ip.split('.')) + p.to_bytes(2, 'big') for ip, p in others if ip.count('.') == 3
        )
        body = bencode({'interval': 5, 'min interval': 2, 'peers': compact})
        self.send_response(200)
        self.send_header('Content-Type', 'text/plain')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)
        print('announce', ih.hex()[:12], me, 'event=' + q.get('event', [''])[0], '->', len(others), flush=True)

    def log_message(self, *args):
        pass


class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True


Server(('0.0.0.0', 6969), Handler).serve_forever()
