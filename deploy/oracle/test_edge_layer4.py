"""Native gameplay shares :443 with the HTTP edge by SNI and ALPN.

The static checks always run. The end-to-end check runs when
OTERYN_EDGE_CADDY names a Caddy binary built with caddy-l4 (CI builds one
from the pins in edge.Dockerfile): it starts that Caddy with the production
listener wrappers and proves the relay is a raw TLS passthrough.
"""
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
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

HERE = Path(__file__).resolve().parent
CADDYFILE = HERE / 'Caddyfile'
GAME_HOST = 'game.oteryn.com'
GAME_ALPN = 'oteryn-game/1'
GAME_UPSTREAM = '172.18.0.11:7172'


def global_block(text):
    """The leading global options block of a Caddyfile, braces balanced."""
    assert text.startswith('{\n')
    depth = 0
    for index, char in enumerate(text):
        depth += {'{': 1, '}': -1}.get(char, 0)
        if depth == 0:
            return text[:index + 1]
    raise AssertionError('unbalanced global block')


class StaticContract(unittest.TestCase):
    def test_gameplay_route_matches_sni_and_alpn_before_tls_and_relays_raw(self):
        text = CADDYFILE.read_text()
        block = global_block(text)
        wrappers = block[block.index('listener_wrappers'):]
        self.assertLess(wrappers.index('layer4'), wrappers.index('\n\t\t\ttls\n'))
        self.assertIn('sni ' + GAME_HOST, wrappers)
        self.assertIn('alpn ' + GAME_ALPN, wrappers)
        self.assertIn('proxy ' + GAME_UPSTREAM, wrappers)
        # No termination and no PROXY header on the gameplay relay.
        self.assertNotRegex(wrappers, r'proxy_protocol|\btls\s*\{[^}]*\}\s*\n\s*proxy|handshake')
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
        tunnel = '172.18.0.20'
        self.assertRegex(global_block(text), r'(?m)^\t\ttrusted_proxies static ' + re.escape(tunnel) + '$')
        snippet = text[text.index('\n(tunnel_only) {'):]
        snippet = snippet[:snippet.index('\n}\n')]
        self.assertIn('@not_tunnel not remote_ip ' + tunnel + '\n', snippet)
        self.assertIn('abort @not_tunnel', snippet)
        apex = text[text.index('\noteryn.com {'):]
        self.assertTrue(apex.startswith('\noteryn.com {\n\timport tunnel_only\n'))
        compose = (HERE / 'tunnel.compose.yml').read_text()
        self.assertRegex(compose, r'(?m)^    image: cloudflare/cloudflared@sha256:[0-9a-f]{64}$')
        self.assertIn('ipv4_address: ' + tunnel, compose)
        self.assertNotIn('ports:', compose)

    def test_apex_publishes_an_unexpired_security_contact(self):
        text = CADDYFILE.read_text()
        apex = text[text.index('\noteryn.com {'):]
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
        sites = re.findall(r'(?m)^([a-z][^\s{(]*(?:, [^\s{]+)*) \{\n((?:\t.*\n)+?)\}', text)
        self.assertTrue(sites)
        for name, body in sites:
            with self.subTest(site=name):
                self.assertIn('\timport no_robots\n', body)

    def test_machine_host_serves_only_native_client_paths(self):
        text = CADDYFILE.read_text()
        self.assertTrue(global_block(text).startswith(
            '{\n\torder abort first\n'
            '\t# The cloudflare_only abort must run before any handle block in a site.\n'))
        self.assertIn('\n(cloudflare_only) {\n\timport tunnel_only\n}\n', text)
        self.assertIn(
            '# Machine host for native clients, served only through the Cloudflare Tunnel\n'
            '# (no challenges on these paths).', text)
        site = text[text.index('\napi.oteryn.com {\n'):]
        site = site[:site.index('\n}\n')]
        self.assertTrue(site.startswith('\napi.oteryn.com {\n\timport no_robots\n\timport cloudflare_only\n'))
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
        self.directory = Path(tempfile.mkdtemp())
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
        self.https, self.http = free_port(), free_port()
        block = global_block(CADDYFILE.read_text()).replace(GAME_UPSTREAM, f'127.0.0.1:{upstream}')
        block = block.replace('{\n', '{\n\tadmin off\n\tskip_install_trust\n\tlocal_certs\n'
                              f'\thttp_port {self.http}\n\thttps_port {self.https}\n', 1)
        config = self.directory / 'Caddyfile'
        config.write_text(block + '\n\nsite.oteryn.test {\n\ttls internal\n\trespond "http-app"\n}\n')
        environment = dict(os.environ, XDG_DATA_HOME=str(self.directory / 'data'),
                           XDG_CONFIG_HOME=str(self.directory / 'config'))
        self.caddy = subprocess.Popen([os.environ['OTERYN_EDGE_CADDY'], 'run', '--config', str(config),
                                       '--adapter', 'caddyfile'], env=environment,
                                      stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        wait_listening(self.https)
        # Caddy issues the `tls internal` site certificate after it starts
        # listening; until then a handshake for that host ends in
        # internal_error. Wait for the certificate, not just the port.
        insecure = ssl.create_default_context()
        insecure.minimum_version = ssl.TLSVersion.TLSv1_2
        insecure.check_hostname = False
        insecure.verify_mode = ssl.CERT_NONE
        end = time.monotonic() + 20.0
        while True:
            try:
                with self.connect('site.oteryn.test', ['http/1.1'], insecure):
                    break
            except (ssl.SSLError, OSError):
                if time.monotonic() > end:
                    raise
                time.sleep(0.1)

    def tearDown(self):
        self.caddy.terminate()
        self.caddy.wait(timeout=10)
        self.caddy.stderr.close()
        self.listener.close()

    def connect(self, server_name, alpn, context):
        context.set_alpn_protocols(alpn)
        raw = socket.create_connection(('127.0.0.1', self.https), timeout=10)
        return context.wrap_socket(raw, server_hostname=server_name)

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
        with self.connect('site.oteryn.test', ['http/1.1'], insecure) as tls:
            tls.sendall(b'GET / HTTP/1.1\r\nHost: site.oteryn.test\r\nConnection: close\r\n\r\n')
            body = b''
            while chunk := tls.recv(4096):
                body += chunk
        self.assertIn(b'http-app', body)
        # The Game host without the Game ALPN is not relayed: browsers and the
        # ACME TLS-ALPN challenge (acme-tls/1) stay with the HTTP app.
        relayed = len(self.seen_alpn)
        for alpn in (['h2', 'http/1.1'], ['acme-tls/1']):
            with self.subTest(alpn=alpn), self.assertRaises((ssl.SSLError, OSError)):
                with self.connect(GAME_HOST, alpn, game) as tls:
                    tls.recv(4)
        self.assertEqual(len(self.seen_alpn), relayed)
        # Port 80 (HTTP-01) is a plain HTTP listener the relay never sees.
        with socket.create_connection(('127.0.0.1', self.http), timeout=10) as plain:
            plain.sendall(b'GET /.well-known/acme-challenge/probe HTTP/1.1\r\n'
                          b'Host: site.oteryn.test\r\nConnection: close\r\n\r\n')
            self.assertTrue(plain.recv(64).startswith(b'HTTP/1.1 '))
        self.assertEqual(len(self.seen_alpn), relayed)


@unittest.skipUnless(os.environ.get('OTERYN_EDGE_CADDY'), 'OTERYN_EDGE_CADDY is unset')
class PortalMaintenance(unittest.TestCase):
    def test_production_routes_switch_to_bilingual_503_and_back(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            http_port, https, admin = free_port(), free_port(), free_port()

            class Upstream(BaseHTTPRequestHandler):
                def do_GET(self):
                    self.send_response(200)
                    self.end_headers()
                    self.wfile.write(self.path.encode())

                def log_message(self, *args):
                    pass

            upstream = ThreadingHTTPServer(('127.0.0.1', 0), Upstream)
            thread = threading.Thread(target=upstream.serve_forever)
            thread.start()
            self.addCleanup(upstream.server_close)
            self.addCleanup(thread.join, 5)
            self.addCleanup(upstream.shutdown)
            config = root / 'Caddyfile'
            marker = root / 'portal-maintenance'
            address = f'127.0.0.1:{upstream.server_port}'
            text = (CADDYFILE.read_text().replace('172.18.0.20', '127.0.0.1')
                    .replace('root /config', f'root {root}').replace('platform:8080', address)
                    .replace('platform:8081', address))
            config.write_text(text.replace('{\n', '{\n\tskip_install_trust\n\tlocal_certs\n'
                                           f'\thttp_port {http_port}\n\thttps_port {https}\n'
                                           f'\tadmin 127.0.0.1:{admin}\n', 1))
            environment = dict(os.environ, XDG_DATA_HOME=str(root / 'data'), XDG_CONFIG_HOME=str(root / 'config'))
            binary = os.environ['OTERYN_EDGE_CADDY']
            with (root / 'edge.log').open('w+') as log:
                process = subprocess.Popen([binary, 'run', '--config', str(config)], env=environment,
                                           stdout=log, stderr=log)
                try:
                    wait_listening(https)
                    # Confirm the production preflight compares stable routes.
                    installed = subprocess.run([binary, 'adapt', '--config', str(config)],
                                               check=True, capture_output=True, text=True)
                    connection = http.client.HTTPConnection('127.0.0.1', admin, timeout=5)
                    connection.request('GET', '/config/')
                    active = json.load(connection.getresponse())
                    connection.close()
                    self.assertEqual(active['apps']['http']['servers'],
                                     json.loads(installed.stdout)['apps']['http']['servers'])
                    routes = (
                        ('oteryn.com', '/pl/register', 200),
                        ('www.oteryn.com', '/en/register', 308),
                        ('gateway.oteryn.com', '/v1/login', 200),
                        ('login.oteryn.com', '/v1/login', 200),
                        ('api.oteryn.com', '/oauth/token', 200),
                        ('api.oteryn.com', '/v1/game-auth/tickets', 200),
                        ('api.oteryn.com', '/browser-only', 404),
                        ('oteryn.com', '/robots.txt', 200),
                        ('oteryn.com', '/.well-known/security.txt', 200),
                        ('game.oteryn.com', '/', 404),
                    )
                    for enabled in (False, True, False):
                        if enabled:
                            marker.touch()
                        else:
                            marker.unlink(missing_ok=True)
                        for host, path, normal in routes:
                            with self.subTest(enabled=enabled, host=host, path=path):
                                status, headers, body = self.request(https, host, path)
                                if enabled and host != 'game.oteryn.com':
                                    self.assertEqual(status, 503)
                                    self.assertEqual(headers.get('Retry-After'), '300')
                                    self.assertEqual(headers.get('Cache-Control'), 'no-store')
                                    self.assertEqual(headers.get('Content-Language'), 'pl, en')
                                    self.assertIn('Przerwa techniczna', body)
                                    self.assertIn('Scheduled maintenance', body)
                                else:
                                    self.assertEqual(status, normal)
                                    self.assertNotIn('Retry-After', headers)
                                    if path == '/v1/game-auth/tickets':
                                        self.assertEqual(body, '/api/v1/game-auth/tickets')
                        if enabled:
                            with self.assertRaises(http.client.RemoteDisconnected):
                                self.request(https, 'oteryn.com', '/', source='127.0.0.2')
                            status, headers, _ = self.request(https, 'api.oteryn.com', '/oauth/token', method='POST')
                            self.assertEqual(status, 503)
                            self.assertEqual(headers.get('Retry-After'), '300')
                finally:
                    process.terminate()
                    process.wait(timeout=10)

    @staticmethod
    def request(port, host, path, *, method='GET', source='127.0.0.1'):
        context = ssl._create_unverified_context()
        context.set_alpn_protocols(['http/1.1'])
        deadline = time.monotonic() + 10
        while True:
            try:
                with socket.create_connection(('127.0.0.1', port), timeout=5, source_address=(source, 0)) as raw:
                    with context.wrap_socket(raw, server_hostname=host) as tls:
                        tls.sendall(f'{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n'.encode())
                        response = http.client.HTTPResponse(tls)
                        response.begin()
                        return response.status, response.headers, response.read().decode()
            except ssl.SSLError:
                if time.monotonic() >= deadline:
                    raise
                time.sleep(0.1)


if __name__ == '__main__':
    unittest.main()
