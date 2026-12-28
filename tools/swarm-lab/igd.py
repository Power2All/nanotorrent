"""A port-mapping router for the lab - enough of one for NanoTorrent, in
whichever of the three protocols run.py picks.

upnp:   answers SSDP searches from the lan, serves a device description with
        one WANIPConnection:1 service, takes AddPortMapping/DeletePortMapping.
igdv2:  the same as an IGDv2 router: the description lists WANIPConnection:2
        (and AddPortMapping must name it), and WANIPv6FirewallControl:1, whose
        AddPinhole/UpdatePinhole/DeletePinhole open the IPv6 firewall. As in
        miniupnpd, a pinhole is only for the IPv6 address that asks for it,
        over IPv6 - so the description server listens on IPv6 too.
natpmp: NAT-PMP (RFC 6886) on 5351 - and turns down PCP requests the way a
        NAT-PMP-only router does, with "unsupported version" in NAT-PMP's format.
pcp:    PCP MAP (RFC 6887) on 5351, and nothing else - over IPv6 as well,
        where a mapping opens the firewall to the client's own address.

A mapping is real: it becomes a DNAT rule from the wan to the lan client, so a
peer on the wan can connect in exactly as through a home router, and it goes
away when its lease runs out unrenewed or is deleted.

On the lan side, port 5000: GET /mappings shows what is mapped and every
request seen (`via` says which protocol); POST /mode with one of the three
switches protocol, dropping every mapping, so each run starts closed."""
import ipaddress
import json
import re
import socket
import struct
import subprocess
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LAN_IP = '10.77.1.2'
LAN_IP6 = 'fd77:1::2'
WAN_IP = '10.77.0.2'
PORT = 5000
ST = 'urn:schemas-upnp-org:service:WANIPConnection:1'
ST2 = 'urn:schemas-upnp-org:service:WANIPConnection:2'
FW = 'urn:schemas-upnp-org:service:WANIPv6FirewallControl:1'


def iface(prefix):
    out = subprocess.run(['ip', '-o', '-4', 'addr', 'show'], capture_output=True, text=True).stdout
    return next(line.split()[1] for line in out.splitlines() if line.split()[3].startswith(prefix))


WAN, LAN = iface('10.77.0.'), iface('10.77.1.')
mappings = {}  # (proto, ext) -> {client, port, expires, via}
requests = []
lock = threading.Lock()
mode = 'upnp'
EPOCH = time.time()
pinholes = {}  # UniqueID -> mappings key
next_id = [0]

DESC = f'''<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
 <specVersion><major>1</major><minor>0</minor></specVersion>
 <device>
  <deviceType>urn:schemas-upnp-org:device:InternetGatewayDevice:1</deviceType>
  <friendlyName>lab router</friendlyName>
  <deviceList><device>
   <deviceType>urn:schemas-upnp-org:device:WANDevice:1</deviceType>
   <friendlyName>lab wan</friendlyName>
   <deviceList><device>
    <deviceType>urn:schemas-upnp-org:device:WANConnectionDevice:1</deviceType>
    <friendlyName>lab wan connection</friendlyName>
    <serviceList><service>
     <serviceType>{ST}</serviceType>
     <serviceId>urn:upnp-org:serviceId:WANIPConn1</serviceId>
     <controlURL>/ctl</controlURL>
     <eventSubURL>/evt</eventSubURL>
     <SCPDURL>/scpd.xml</SCPDURL>
    </service></serviceList>
   </device></deviceList>
  </device></deviceList>
 </device>
</root>
'''


DESC2 = (DESC.replace('InternetGatewayDevice:1', 'InternetGatewayDevice:2')
         .replace('WANDevice:1', 'WANDevice:2').replace('WANConnectionDevice:1', 'WANConnectionDevice:2')
         .replace(f'<serviceType>{ST}</serviceType>', f'<serviceType>{ST2}</serviceType>')
         .replace('</service></serviceList>', f'''</service><service>
     <serviceType>{FW}</serviceType>
     <serviceId>urn:upnp-org:serviceId:WANIPv6FC1</serviceId>
     <controlURL>/ctl6</controlURL>
     <eventSubURL>/evt6</eventSubURL>
     <SCPDURL>/scpd6.xml</SCPDURL>
    </service></serviceList>'''))
assert ST2 in DESC2 and FW in DESC2


def rules(proto, ext, client, port):
    p = proto.lower()
    if ':' in client:  # IPv6: no NAT, only the firewall to open
        return [['{}', 'FORWARD', '-i', WAN, '-o', LAN, '-p', p, '-d', client, '--dport', str(port), '-j', 'ACCEPT']]
    return [
        ['-t', 'nat', '{}', 'PREROUTING', '-i', WAN, '-p', p, '--dport', str(ext),
         '-j', 'DNAT', '--to-destination', f'{client}:{port}'],
        ['{}', 'FORWARD', '-i', WAN, '-o', LAN, '-p', p, '-d', client, '--dport', str(port), '-j', 'ACCEPT'],
    ]


def apply(op, proto, ext, client, port):
    for r in rules(proto, ext, client, port):
        # Inserted, so the ACCEPT lands ahead of router.sh's DROP.
        tool = 'ip6tables' if ':' in client else 'iptables'
        subprocess.run([tool] + [('-I' if op == 'add' else '-D') if a == '{}' else a for a in r], check=True)


def put(via, proto, ext, client, port, lease):
    """Map, or with lease 0 unmap; the caller holds `lock`."""
    key = (proto, ext, 6 if ':' in client else 4)
    old = mappings.get(key)
    if old and (old['client'], old['port']) != (client, port):
        if lease == 0:
            return  # someone else's: not this client's to delete
        apply('del', proto, ext, old['client'], old['port'])
        old = None
    if lease == 0:
        if old:
            apply('del', proto, ext, client, port)
            del mappings[key]
        return
    if not old:
        apply('add', proto, ext, client, port)
    mappings[key] = {'client': client, 'port': port, 'via': via,
                              'expires': time.time() + lease}


def field(body, name):
    m = re.search(rf'<{name}>([^<]*)</{name}>', body)
    return m.group(1).strip() if m else ''


class Http(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def reply(self, code, body, ctype='text/xml; charset="utf-8"'):
        data = body.encode()
        self.send_response(code)
        self.send_header('Content-Type', ctype)
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path == '/root.xml':
            return self.reply(200, DESC2 if mode == 'igdv2' else DESC)
        if self.path == '/mappings':
            with lock:
                active = [{'proto': k[0], 'ext': k[1], 'family': k[2], **v} for k, v in mappings.items()]
                return self.reply(200, json.dumps({'now': time.time(), 'active': active, 'requests': requests}),
                                  'application/json')
        self.reply(404, '')

    def do_POST(self):
        global mode
        body = self.rfile.read(int(self.headers.get('Content-Length', 0))).decode(errors='replace')
        if self.path == '/mode':
            with lock:
                mode = body.strip()
                for key, m in list(mappings.items()):
                    apply('del', key[0], key[1], m['client'], m['port'])
                mappings.clear()
            print(f'igd: now speaking {mode}', flush=True)
            return self.reply(200, mode, 'text/plain')
        if mode not in ('upnp', 'igdv2'):
            return self.reply(404, '')
        service, _, action = self.headers.get('SOAPAction', '').strip('"').rpartition('#')
        if mode == 'igdv2' and self.path == '/ctl6' and service == FW:
            return self.pinhole(action, body)
        if service != (ST2 if mode == 'igdv2' else ST) or self.path != '/ctl':
            # A strict router: the action has to name the service it listed.
            requests.append({'t': time.time(), 'via': mode, 'action': action, 'service': service,
                             'from': self.client_address[0], 'refused': 401})
            return self.fault(401, 'Invalid Action')
        proto, ext = field(body, 'NewProtocol').upper(), int(field(body, 'NewExternalPort') or 0)
        entry = {'t': time.time(), 'via': mode, 'from': self.client_address[0], 'action': action,
                 'proto': proto, 'ext': ext}
        with lock:
            if action == 'AddPortMapping':
                client, port = field(body, 'NewInternalClient'), int(field(body, 'NewInternalPort') or 0)
                lease = int(field(body, 'NewLeaseDuration') or 0)
                entry.update(client=client, port=port, lease=lease,
                             description=field(body, 'NewPortMappingDescription'))
                # UPnP's lease 0 means "for ever"; a day is for ever here.
                put(mode, proto, ext, client, port, lease or 86400)
            elif action == 'DeletePortMapping':
                old = mappings.pop((proto, ext, 4), None)
                if old:
                    apply('del', proto, ext, old['client'], old['port'])
            else:
                requests.append(entry)
                return self.reply(500, '')
            requests.append(entry)
        print(f'igd: {entry}', flush=True)
        self.answer(action, service)

    def answer(self, action, service, out=''):
        self.reply(200, f'<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" '
                        f's:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body>'
                        f'<u:{action}Response xmlns:u="{service}">{out}</u:{action}Response></s:Body></s:Envelope>')

    def fault(self, code, text):
        self.reply(500, '<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" '
                        's:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><s:Fault>'
                        '<faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail>'
                        f'<UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>{code}</errorCode>'
                        f'<errorDescription>{text}</errorDescription></UPnPError></detail></s:Fault></s:Body>'
                        '</s:Envelope>')

    def pinhole(self, action, body):
        """WANIPv6FirewallControl:1, as miniupnpd does it in secure mode."""
        asker = self.client_address[0]
        asker = asker[7:] if asker.startswith('::ffff:') else asker
        entry = {'t': time.time(), 'via': 'igdv2-6', 'from': asker, 'action': action}
        with lock:
            requests.append(entry)
            if action == 'AddPinhole':
                client, port = field(body, 'InternalClient'), int(field(body, 'InternalPort') or 0)
                proto = {'6': 'TCP', '17': 'UDP'}.get(field(body, 'Protocol'))
                lease = int(field(body, 'LeaseTime') or 0)
                entry.update(client=client, port=port, proto=proto, lease=lease)
                if ':' not in asker or ipaddress.ip_address(asker) != ipaddress.ip_address(client or '::'):
                    entry['refused'] = 606
                    return self.fault(606, 'Action not authorized')
                if not proto or not 1 <= lease <= 86400:
                    entry['refused'] = 402
                    return self.fault(402, 'Invalid Args')
                put('igdv2-6', proto, port, client, port, lease)
                next_id[0] += 1
                pinholes[str(next_id[0])] = (proto, port, 6)
                mappings[(proto, port, 6)]['id'] = str(next_id[0])
                print(f'igd: {entry}', flush=True)
                return self.answer(action, FW, f'<UniqueID>{next_id[0]}</UniqueID>')
            uid = field(body, 'UniqueID')
            key = pinholes.get(uid)
            m = mappings.get(key) if key else None
            entry.update(id=uid)
            if not m or m.get('id') != uid:
                entry['refused'] = 704
                return self.fault(704, 'NoSuchEntry')
            entry.update(client=m['client'], port=m['port'], proto=key[0])
            if ':' not in asker or ipaddress.ip_address(asker) != ipaddress.ip_address(m['client']):
                entry['refused'] = 606
                return self.fault(606, 'Action not authorized')
            if action == 'UpdatePinhole':
                lease = int(field(body, 'NewLeaseTime') or 0)
                entry['lease'] = lease
                m['expires'] = time.time() + lease
            elif action == 'DeletePinhole':
                entry['lease'] = 0
                put('igdv2-6', key[0], key[1], m['client'], m['port'], 0)
                del pinholes[uid]
            else:
                entry['refused'] = 401
                return self.fault(401, 'Invalid Action')
        print(f'igd: {entry}', flush=True)
        self.answer(action, FW)


def expire():
    while True:
        time.sleep(2)
        with lock:
            for key, m in list(mappings.items()):
                if m['expires'] < time.time():
                    apply('del', key[0], key[1], m['client'], m['port'])
                    del mappings[key]
                    pinholes.pop(m.get('id'), None)
                    print(f'igd: lease ran out for {key}', flush=True)


def ssdp():
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM, socket.IPPROTO_UDP)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(('', 1900))
    s.setsockopt(socket.IPPROTO_IP, socket.IP_ADD_MEMBERSHIP,
                 struct.pack('4s4s', socket.inet_aton('239.255.255.250'), socket.inet_aton(LAN_IP)))
    while True:
        data, addr = s.recvfrom(4096)
        text = data.decode(errors='replace')
        # The lan only: a router does not offer to open ports to the wan.
        if mode not in ('upnp', 'igdv2') or not addr[0].startswith('10.77.1.') or not text.startswith('M-SEARCH'):
            continue
        m = re.search(r'(?im)^st:\s*(\S+)', text)
        st = m.group(1) if m else ''
        offered = [ST, 'upnp:rootdevice', 'ssdp:all', 'urn:schemas-upnp-org:device:InternetGatewayDevice:1']
        if mode == 'igdv2':
            # A device answers for lower versions of what it has too.
            offered += [ST2, FW, 'urn:schemas-upnp-org:device:InternetGatewayDevice:2']
        if st not in offered:
            continue
        s.sendto((f'HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=120\r\nST: {st}\r\n'
                  f'USN: uuid:lab-router::{st}\r\nEXT:\r\nSERVER: lab/1 UPnP/1.0 igd.py/1\r\n'
                  f'LOCATION: http://{LAN_IP}:{PORT}/root.xml\r\n\r\n').encode(), addr)
        print(f'igd: answered a search for {st} from {addr[0]}', flush=True)


def natpmp_answer(r, client):
    """RFC 6886 sections 3.2 and 3.3; None to stay silent."""
    epoch = int(time.time() - EPOCH)
    if len(r) < 2 or r[0] != 0:
        return None
    if r[1] == 0:  # the outside address
        return struct.pack('>BBHI4s', 0, 128, 0, epoch, socket.inet_aton(WAN_IP))
    if r[1] not in (1, 2) or len(r) < 12:
        return None
    _, op, _, port, ext, lease = struct.unpack('>BBHHHI', r[:12])
    proto = 'UDP' if op == 1 else 'TCP'
    ext = ext or port
    entry = {'t': time.time(), 'via': 'natpmp', 'from': client, 'proto': proto, 'ext': ext,
             'client': client, 'port': port, 'lease': lease}
    with lock:
        put('natpmp', proto, ext, client, port, lease)
        requests.append(entry)
    print(f'igd: {entry}', flush=True)
    return struct.pack('>BBHIHHI', 0, 128 + op, 0, epoch, port, ext if lease else 0, lease)


def pcp_answer(r, client):
    """RFC 6887 sections 7.2 and 11.1: MAP only."""
    if len(r) < 60 or r[0] != 2 or r[1] != 1:
        return None
    lease = struct.unpack('>I', r[4:8])[0]
    nonce, protocol = r[24:36], r[36]
    port, ext = struct.unpack('>HH', r[40:44])
    proto = {6: 'TCP', 17: 'UDP'}.get(protocol)
    if proto is None:
        return None
    ext = ext or port
    # The client's own idea of its address must be where the request came
    # from (section 8.1): a mismatch means a NAT in between, which PCP refuses.
    said = ipaddress.IPv6Address(r[8:24])
    said = str(said.ipv4_mapped or said)
    v6 = ':' in client
    via = 'pcp6' if v6 else 'pcp'
    entry = {'t': time.time(), 'via': via, 'from': client, 'proto': proto, 'ext': ext,
             'client': client, 'port': port, 'lease': lease, 'said': said}
    with lock:
        requests.append(entry)
        if ipaddress.ip_address(said) != ipaddress.ip_address(client):
            code = 12  # ADDRESS_MISMATCH
        else:
            # IPv6: the port outside is the port inside, the address the
            # client's own - a firewall hole, not a translation.
            ext = port if v6 else ext
            put(via, proto, ext, client, port, lease)
            code = 0
    print(f'igd: {entry}', flush=True)
    outside = ipaddress.IPv6Address(client).packed if v6 else b'\0' * 10 + b'\xff\xff' + socket.inet_aton(WAN_IP)
    return (struct.pack('>BBBBII12x', 2, 0x81, 0, code, lease, int(time.time() - EPOCH)) + nonce
            + struct.pack('>B3xHH', protocol, port, ext) + outside)


def port_control(family, address):
    s = socket.socket(family, socket.SOCK_DGRAM)
    s.bind((address, 5351))
    while True:
        r, addr = s.recvfrom(1100)
        if family == socket.AF_INET6:
            # NAT-PMP has no IPv6 form: only a PCP router answers here.
            reply = pcp_answer(r, addr[0]) if mode == 'pcp' else None
        elif mode == 'natpmp' and r[:1] == b'\2':
            reply = struct.pack('>BBHI', 0, 0x81, 1, int(time.time() - EPOCH))  # UNSUPP_VERSION
        elif mode == 'natpmp':
            reply = natpmp_answer(r, addr[0])
        elif mode == 'pcp':
            reply = pcp_answer(r, addr[0])
        else:
            reply = None  # a UPnP-only router: nothing listens
        if reply:
            s.sendto(reply, addr)


threading.Thread(target=expire, daemon=True).start()
threading.Thread(target=ssdp, daemon=True).start()
threading.Thread(target=port_control, args=(socket.AF_INET, LAN_IP), daemon=True).start()
threading.Thread(target=port_control, args=(socket.AF_INET6, LAN_IP6), daemon=True).start()
print(f'igd: lan {LAN} wan {WAN}, description at http://{LAN_IP}:{PORT}/root.xml', flush=True)


class Http6(ThreadingHTTPServer):
    address_family = socket.AF_INET6


threading.Thread(target=Http6((LAN_IP6, PORT), Http).serve_forever, daemon=True).start()
ThreadingHTTPServer((LAN_IP, PORT), Http).serve_forever()
