"""Offline range refresh and Oracle edge checks.

When OTERYN_EDGE_CADDY points to the pinned build with caddy-l4, also exercise
the production routes with local TLS, loopback peers and a local upstream.
"""
import http.server
import importlib.util
import io
import os
from pathlib import Path
import re
import socket
import ssl
import subprocess
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
CADDYFILE = HERE / 'Caddyfile'
GAME_HOST = 'game.oteryn.com'
GAME_ALPN = 'oteryn-game/1'
GATEWAY_HOST = 'gateway.oteryn.com'
GAME_UPSTREAM = '172.18.0.11:7172'
TUNNEL_SITE = 'https://oteryn.com:8443'
TUNNEL_PEER = '172.18.0.20'
CF_PEER = '127.0.0.2'
LOCAL_TUNNEL_PEER = '127.0.0.3'
FIXTURES = {
    4: b'''173.245.48.0/20
103.21.244.0/22
103.22.200.0/22
103.31.4.0/22
141.101.64.0/18
108.162.192.0/18
190.93.240.0/20
188.114.96.0/20
104.16.0.0/13
172.64.0.0/13
''',
    6: b'''2400:cb00::/32
2606:4700::/32
2803:f800::/32
2a06:98c0::/29
2c0f:f248::/32
''',
}

spec = importlib.util.spec_from_file_location('cloudflare_ips', HERE / 'cloudflare-ips.py')
cloudflare_ips = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cloudflare_ips)


def fixture_response(request, *, timeout, fixtures=FIXTURES):
    version = {cloudflare_ips.SOURCE.format(v): v for v in FIXTURES}[request.full_url]
    response = io.BytesIO(fixtures[version])
    response.status = 200
    response.geturl = lambda: request.full_url
    return response


class CloudflareRefresh(unittest.TestCase):
    def test_refresh_replaces_file_atomically_with_both_families(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / 'cloudflare' / 'ips.caddy'
            output.parent.mkdir()
            output.write_text('last good')
            replace = os.replace

            def replace_file(temporary, destination):
                self.assertEqual(output.read_text(), 'last good')
                self.assertEqual(Path(temporary).parent, output.parent)
                self.assertEqual(destination, output)
                replace(temporary, destination)

            with patch.object(cloudflare_ips.urllib.request, 'urlopen', side_effect=fixture_response) as fetch:
                with patch.object(cloudflare_ips.os, 'replace', side_effect=replace_file) as atomic:
                    cloudflare_ips.refresh(output)
            self.assertEqual(
                [call.args[0].full_url for call in fetch.call_args_list],
                ['https://www.cloudflare.com/ips-v4', 'https://www.cloudflare.com/ips-v6'],
            )
            atomic.assert_called_once()
            expected = {cidr for body in FIXTURES.values() for cidr in body.decode().splitlines()}
            rules = [line for line in output.read_text().splitlines() if 'static ' in line or 'remote_ip ' in line]
            self.assertEqual(len(rules), 3)
            for rule in rules:
                self.assertEqual({word for word in rule.split() if '/' in word}, expected)
            self.assertEqual(list(output.parent.iterdir()), [output])

    def test_invalid_or_implausible_second_feed_preserves_existing_snippet(self):
        invalid = {
            'empty': b'',
            'truncated': FIXTURES[6].splitlines()[0],
            'oversized': b'x' * (cloudflare_ips.MAX_BYTES + 1),
            'malformed': FIXTURES[6] + b'not a CIDR\n',
            'bare address': FIXTURES[6] + b'2607:f8b0::\n',
            'scoped IPv6': FIXTURES[6] + b'2607:f8b0::%eth0/32\n',
            'host bits': FIXTURES[6] + b'2607:f8b0::1/32\n',
            'wrong family': FIXTURES[6] + b'104.16.0.0/13\n',
            'non-global': FIXTURES[6] + b'fd00::/32\n',
            'multicast': FIXTURES[6] + b'ff00::/32\n',
            'too broad': FIXTURES[6] + b'2000::/3\n',
            'overlap': FIXTURES[6] + b'2606:4700::/33\n',
        }
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / 'ips.caddy'
            output.write_bytes(b'last good')
            for name, invalid_feed in invalid.items():
                with self.subTest(name=name):
                    def fetch(request, *, timeout):
                        return fixture_response(request, timeout=timeout, fixtures={**FIXTURES, 6: invalid_feed})

                    with patch.object(cloudflare_ips.urllib.request, 'urlopen', side_effect=fetch):
                        with self.assertRaises(ValueError):
                            cloudflare_ips.refresh(output)
                    self.assertEqual(output.read_bytes(), b'last good')
                    self.assertEqual(list(output.parent.iterdir()), [output])

    def test_redirected_feed_preserves_existing_snippet(self):
        def redirected_response(request, *, timeout):
            response = fixture_response(request, timeout=timeout)
            response.geturl = lambda: 'http://www.cloudflare.com/ips-v4'
            return response

        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / 'ips.caddy'
            output.write_bytes(b'last good')
            with patch.object(cloudflare_ips.urllib.request, 'urlopen', side_effect=redirected_response):
                with self.assertRaisesRegex(ValueError, 'redirected'):
                    cloudflare_ips.refresh(output)
            self.assertEqual(output.read_bytes(), b'last good')

    def test_failed_replace_cleans_up_temporary_file(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / 'ips.caddy'
            output.write_bytes(b'last good')
            with patch.object(cloudflare_ips.urllib.request, 'urlopen', side_effect=fixture_response):
                with patch.object(cloudflare_ips.os, 'replace', side_effect=OSError('replace failed')):
                    with self.assertRaises(OSError):
                        cloudflare_ips.refresh(output)
            self.assertEqual(output.read_bytes(), b'last good')
            self.assertEqual(list(output.parent.iterdir()), [output])


def global_block(text):
    """The leading global options block of a Caddyfile, braces balanced."""
    start = text.index('\n{\n') + 1
    depth = 0
    for index, char in enumerate(text[start:], start):
        depth += {'{': 1, '}': -1}.get(char, 0)
        if depth == 0:
            return text[start:index + 1]
    raise AssertionError('unbalanced global block')


class StaticContract(unittest.TestCase):
    def test_gameplay_route_matches_sni_and_alpn_before_tls_and_relays_raw(self):
        text = CADDYFILE.read_text()
        block = global_block(text)
        wrappers = block[block.rindex('listener_wrappers'):]
        self.assertLess(wrappers.index('layer4'), wrappers.index('\n\t\t\ttls\n'))
        self.assertIn('sni ' + GAME_HOST, wrappers)
        self.assertIn('alpn ' + GAME_ALPN, wrappers)
        self.assertIn('proxy ' + GAME_UPSTREAM, wrappers)
        # No termination and no PROXY header on the gameplay relay.
        self.assertNotIn('proxy_protocol', wrappers)
        self.assertIn(f'route @gameplay {{\n\t\t\t\t\tproxy {GAME_UPSTREAM}\n\t\t\t\t}}', wrappers)
        # The HTTP site for the Game host stays only for its ACME certificate.
        site = text[text.index('\ngame.oteryn.com {'):]
        self.assertNotIn('reverse_proxy', site)

    def test_runtime_compose_keeps_the_game_listener_private_at_the_relay_address(self):
        compose = (HERE / 'game-runtime.compose.yml').read_text()
        game = compose.split('\n  ops:\n', 1)[0]
        self.assertNotIn('ports:', game)
        self.assertNotIn('7172:7172', compose)
        self.assertIn('ipv4_address: ' + GAME_UPSTREAM.split(':')[0], game)

    def test_edge_image_is_built_from_pinned_inputs(self):
        dockerfile = (HERE / 'edge.Dockerfile').read_text()
        froms = re.findall(r'(?m)^FROM (\S+)', dockerfile)
        self.assertEqual(len(froms), 2)
        for image in froms:
            self.assertRegex(image, r'^caddy:[^@]+@sha256:[0-9a-f]{64}$')
        self.assertRegex(dockerfile, r'xcaddy build v\d+\.\d+\.\d+ --with github\.com/mholt/caddy-l4@v\d+\.\d+\.\d+\n')
        compose = (HERE / 'edge.compose.yml').read_text()
        self.assertRegex(compose, r'(?m)^    image: oteryn-edge:2\.11\.7-l4-0\.1\.3$')
        # The rollback image is the stock base of the final stage.
        self.assertIn(froms[1], (HERE / 'README.md').read_text())

    def test_apex_is_served_only_through_the_tunnel(self):
        text = CADDYFILE.read_text()
        tunnel = TUNNEL_PEER
        self.assertRegex(global_block(text),
                         r'(?m)^\tservers :8443 \{\n\t\ttrusted_proxies static ' + re.escape(tunnel) + '$')
        snippet = text[text.index('\n(tunnel_only) {'):]
        snippet = snippet[:snippet.index('\n}\n')]
        self.assertIn('@not_tunnel not remote_ip ' + tunnel + '\n', snippet)
        self.assertIn('abort @not_tunnel', snippet)
        apex = text[text.index(f'\n{TUNNEL_SITE} {{'):]
        self.assertTrue(apex.startswith(f'\n{TUNNEL_SITE} {{\n\timport tunnel_only\n'))
        compose = (HERE / 'tunnel.compose.yml').read_text()
        self.assertRegex(compose, r'(?m)^    image: cloudflare/cloudflared@sha256:[0-9a-f]{64}$')
        self.assertIn('ipv4_address: ' + tunnel, compose)
        self.assertNotIn('ports:', compose)
        self.assertNotIn('8443:', (HERE / 'edge.compose.yml').read_text())
        self.assertNotIn('\noteryn.com {', text)

    def test_apex_publishes_an_unexpired_security_contact(self):
        text = CADDYFILE.read_text()
        apex = text[text.index(f'\n{TUNNEL_SITE} {{'):]
        apex = apex[:apex.index('\n}\n')]
        block = apex[apex.index('\thandle /.well-known/security.txt {\n'):]
        self.assertIn('\t\t\tContact: mailto:security@oteryn.com\n', block)
        self.assertIn('\t\t\tCanonical: https://oteryn.com/.well-known/security.txt\n', block)
        expires = re.search(r'\t\t\tExpires: (\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ)\n', block).group(1)
        self.assertGreater(expires, time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime()))
        self.assertLess(block.index('security.txt {'), apex.index('reverse_proxy platform:8080'))

    def test_every_site_is_kept_out_of_indexes_before_launch(self):
        text = CADDYFILE.read_text()
        snippet = text[text.index('\n(no_robots) {'):]
        snippet = snippet[:snippet.index('\n}\n')]
        self.assertIn('header X-Robots-Tag "noindex, nofollow, noarchive"', snippet)
        self.assertIn('respond "User-agent: *\nDisallow: /\n" 200', snippet)
        sites = re.findall(r'(?m)^((?:https://)?[a-z.]*oteryn\.com[^\s{]*(?:, [^\s{]+)*) \{\n'
                           r'((?:\t.*\n)+?)\}', text)
        self.assertEqual({name for name, _ in sites},
                         {'www.oteryn.com', 'gateway.oteryn.com, login.oteryn.com',
                          'api.oteryn.com', 'game.oteryn.com', TUNNEL_SITE})
        for name, body in sites:
            with self.subTest(site=name):
                self.assertIn('\timport no_robots\n', body)

    def test_machine_host_serves_only_native_client_paths(self):
        text = CADDYFILE.read_text()
        site = text[text.index('\napi.oteryn.com {\n'):]
        site = site[:site.index('\n}\n')]
        self.assertNotIn('tunnel_only', site)
        self.assertIn('@machine path /oauth/token /api/v1/* /v1/client/directory /v1/client/channel-probes /updates/*\n', site)
        self.assertIn('rewrite @native_ticket /api/v1/game-auth/tickets', site)
        self.assertIn('\thandle {\n\t\trespond 404\n\t}', site)
        self.assertEqual(site.count('reverse_proxy'), 1)
        self.assertNotIn('/oauth/authorize', site)


def free_port():
    with socket.socket() as probe:
        probe.bind(('127.0.0.1', 0))
        return probe.getsockname()[1]


def wait_listening(port, deadline=20.0):
    end = time.monotonic() + deadline
    while time.monotonic() < end:
        try:
            with socket.create_connection(('127.0.0.1', port), timeout=0.5):
                return
        except OSError:
            time.sleep(0.1)
    raise AssertionError(f'port {port} never listened')


@unittest.skipUnless(os.environ.get('OTERYN_EDGE_CADDY'), 'OTERYN_EDGE_CADDY is unset')
class Passthrough(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)
        self.cert, self.key = self.directory / 'game.crt', self.directory / 'game.key'
        subprocess.run(['openssl', 'req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256',
                        '-nodes', '-days', '1', '-subj', '/CN=' + GAME_HOST,
                        '-addext', 'subjectAltName=DNS:' + GAME_HOST,
                        '-keyout', str(self.key), '-out', str(self.cert)],
                       check=True, capture_output=True)
        self.seen_alpn = []
        upstream = free_port()
        server = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        server.minimum_version = ssl.TLSVersion.TLSv1_3
        server.set_alpn_protocols([GAME_ALPN])
        server.load_cert_chain(self.cert, self.key)
        self.listener = socket.create_server(('127.0.0.1', upstream))
        self.addCleanup(self.listener.close)

        def serve():
            while True:
                try:
                    raw, _ = self.listener.accept()
                except OSError:
                    return
                try:
                    with server.wrap_socket(raw, server_side=True) as tls:
                        self.seen_alpn.append(tls.selected_alpn_protocol())
                        tls.sendall(b'GAME')
                except (OSError, ssl.SSLError):
                    pass

        threading.Thread(target=serve, daemon=True).start()
        class Gateway(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                body = ('http-app ' + self.headers['X-Forwarded-For']).encode()
                self.send_response(200)
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_):
                pass

        gateway = http.server.HTTPServer(('127.0.0.1', 0), Gateway)
        threading.Thread(target=gateway.serve_forever, kwargs={'poll_interval': 0.05}, daemon=True).start()
        self.addCleanup(gateway.server_close)
        self.addCleanup(gateway.shutdown)

        self.https, self.http, self.tunnel, self.health = (free_port() for _ in range(4))
        snippet = self.directory / 'cloudflare' / 'ips.caddy'
        with patch.object(cloudflare_ips.urllib.request, 'urlopen', side_effect=fixture_response):
            cloudflare_ips.refresh(snippet)
        # Substitute a loopback peer in the generated matcher and trust rules.
        snippet.write_text(snippet.read_text().replace('173.245.48.0/20', CF_PEER + '/32'))
        candidate = (CADDYFILE.read_text()
                     .replace(GAME_UPSTREAM, f'127.0.0.1:{upstream}')
                     .replace('platform:8081', f'127.0.0.1:{gateway.server_port}')
                     .replace(TUNNEL_PEER, LOCAL_TUNNEL_PEER)
                     .replace(':8443', f':{self.tunnel}')
                     .replace(':8082', f':{self.health}')
                     .replace('servers :80 {', f'servers :{self.http} {{'))
        candidate = re.sub(r'\n\ttls \{\n\t\tissuer acme \{.*?\n\t\}', '', candidate, flags=re.S)
        candidate = candidate.replace('\n{\n', '\n{\n\tadmin off\n\tskip_install_trust\n\tlocal_certs\n'
                                      f'\thttp_port {self.http}\n\thttps_port {self.https}\n', 1)
        config = self.directory / 'Caddyfile'
        config.write_text(candidate)
        environment = dict(os.environ, XDG_DATA_HOME=str(self.directory / 'data'),
                           XDG_CONFIG_HOME=str(self.directory / 'config'))
        log = self.directory / 'caddy.log'
        with log.open('w') as stream:
            self.caddy = subprocess.Popen([os.environ['OTERYN_EDGE_CADDY'], 'run', '--config', str(config),
                                           '--adapter', 'caddyfile'], env=environment,
                                          stdout=subprocess.DEVNULL, stderr=stream)
        self.addCleanup(self.stop_caddy)
        try:
            wait_listening(self.https)
        except AssertionError as error:
            raise AssertionError(log.read_text()) from error
        # Caddy issues the local site certificate after it starts
        # listening; until then a handshake for that host ends in
        # internal_error. Wait for the certificate, not just the port.
        insecure = ssl.create_default_context()
        insecure.minimum_version = ssl.TLSVersion.TLSv1_2
        insecure.check_hostname = False
        insecure.verify_mode = ssl.CERT_NONE
        end = time.monotonic() + 20.0
        while True:
            try:
                with self.connect(GATEWAY_HOST, ['http/1.1'], insecure, peer=CF_PEER):
                    break
            except (ssl.SSLError, OSError):
                if time.monotonic() > end:
                    raise
                time.sleep(0.1)

    def stop_caddy(self):
        self.caddy.terminate()
        self.caddy.wait(timeout=10)

    def connect(self, server_name, alpn, context, peer='127.0.0.1', port=None):
        context.set_alpn_protocols(alpn)
        raw = socket.create_connection(('127.0.0.1', port or self.https), timeout=10,
                                       source_address=(peer, 0))
        return context.wrap_socket(raw, server_hostname=server_name)

    def request(self, connection, host, path, connecting_ip=None):
        headers = f'GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n'
        if connecting_ip:
            headers += f'CF-Connecting-IP: {connecting_ip}\r\nX-Forwarded-For: 192.0.2.2\r\n'
        connection.sendall((headers + '\r\n').encode('ascii'))
        with connection.makefile('rb') as stream:
            return stream.read()

    def test_gameplay_is_relayed_without_termination_and_the_rest_reaches_http(self):
        # The client verifies the Game node's own certificate end to end and
        # negotiates TLS 1.3 with the Game ALPN: the edge did not terminate.
        game = ssl.create_default_context(cafile=str(self.cert))
        game.minimum_version = ssl.TLSVersion.TLSv1_3
        for _ in range(3):
            with self.connect(GAME_HOST, [GAME_ALPN], game) as tls:
                self.assertEqual(tls.version(), 'TLSv1.3')
                self.assertEqual(tls.selected_alpn_protocol(), GAME_ALPN)
                self.assertEqual(tls.recv(4), b'GAME')
        self.assertEqual(self.seen_alpn, [GAME_ALPN] * 3)
        # Any other connection continues to the HTTP app.
        insecure = ssl.create_default_context()
        insecure.minimum_version = ssl.TLSVersion.TLSv1_2
        insecure.check_hostname = False
        insecure.verify_mode = ssl.CERT_NONE
        with self.connect(GATEWAY_HOST, ['http/1.1'], insecure, peer=CF_PEER) as tls:
            response = self.request(tls, GATEWAY_HOST, '/', connecting_ip='2001:db8::5')
        self.assertIn(b'http-app', response)
        self.assertTrue(response.endswith(b'http-app 2001:db8::5'))
        with self.connect(GATEWAY_HOST, ['http/1.1'], insecure, peer=CF_PEER) as tls:
            response = self.request(tls, GATEWAY_HOST, '/')
        self.assertTrue(response.endswith(b'http-app 127.0.0.2'))
        # The Game host without the Game ALPN is not relayed: browsers and the
        # ACME TLS-ALPN challenge (acme-tls/1) stay with the HTTP app.
        relayed = len(self.seen_alpn)
        for alpn in (['h2', 'http/1.1'], ['acme-tls/1']):
            with self.subTest(alpn=alpn), self.assertRaises((ssl.SSLError, OSError)):
                with self.connect(GAME_HOST, alpn, game) as tls:
                    tls.recv(4)
        self.assertEqual(len(self.seen_alpn), relayed)
        # Cloudflare reaches HTTP on :80 without entering the gameplay relay.
        with socket.create_connection(('127.0.0.1', self.http), timeout=10,
                                      source_address=(CF_PEER, 0)) as plain:
            response = self.request(plain, GATEWAY_HOST, '/.well-known/acme-challenge/probe')
            self.assertTrue(response.startswith(b'HTTP/1.1 308 '))
        self.assertEqual(len(self.seen_alpn), relayed)
        # Direct TLS probes still see the origin certificates. The connection
        # closes without reaching the HTTPS app, even with a forged header.
        origin_ca = self.directory / 'data' / 'caddy' / 'pki' / 'authorities' / 'local' / 'root.crt'
        origin = ssl.create_default_context(cafile=str(origin_ca))
        origin.minimum_version = ssl.TLSVersion.TLSv1_3
        for host in ('oteryn.com', 'www.oteryn.com', 'api.oteryn.com', 'login.oteryn.com',
                     GATEWAY_HOST, GAME_HOST):
            with self.subTest(certificate=host):
                with self.connect(host, [], origin) as tls:
                    self.assertEqual(tls.version(), 'TLSv1.3')
                    self.assertTrue(tls.getpeercert())
        with self.connect(GATEWAY_HOST, [], origin) as tls:
            try:
                response = self.request(tls, GATEWAY_HOST, '/', connecting_ip=CF_PEER)
            except ConnectionResetError:
                response = b''
            self.assertEqual(response, b'')
        # Even a Cloudflare IP in CF-Connecting-IP cannot open the origin.
        with socket.create_connection(('127.0.0.1', self.http), timeout=10) as plain:
            try:
                response = self.request(plain, GATEWAY_HOST, '/', connecting_ip=CF_PEER)
            except ConnectionResetError:
                response = b''
            self.assertEqual(response, b'')

        # The tunnel listener accepts only the connector, even from a Cloudflare peer.
        for peer in ('127.0.0.1', CF_PEER, LOCAL_TUNNEL_PEER):
            with self.subTest(tunnel_peer=peer):
                with self.connect('oteryn.com', ['http/1.1'], insecure, peer=peer, port=self.tunnel) as tls:
                    response = self.request(tls, 'oteryn.com', '/.well-known/security.txt')
                if peer == LOCAL_TUNNEL_PEER:
                    self.assertIn(b'Contact: mailto:security@oteryn.com', response)
                else:
                    self.assertEqual(response, b'')
        with socket.create_connection(('127.0.0.1', self.health), timeout=10) as health:
            self.assertTrue(self.request(health, 'localhost', '/healthz').startswith(b'HTTP/1.1 200 '))
        with socket.create_connection(('127.0.0.1', self.health), timeout=10) as health:
            self.assertTrue(self.request(health, 'localhost', '/').startswith(b'HTTP/1.1 404 '))


if __name__ == '__main__':
    unittest.main()
