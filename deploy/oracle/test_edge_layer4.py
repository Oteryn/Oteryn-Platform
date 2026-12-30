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
GAME2_UPSTREAM = '172.18.0.13:7172'
NATIVE_UPSTREAM = '172.18.0.12:9444'


PLACEHOLDER = re.compile(r'\{\$([A-Z0-9_]+):([^{}]+)\}')


def served_text():
    """The Caddyfile as production serves it, where no name is configured."""
    return PLACEHOLDER.sub(r'\2', CADDYFILE.read_text())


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
        text = served_text()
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

    def test_host_names_default_to_production_and_a_test_host_must_set_them_all(self):
        defaults = {
            'OTERYN_EDGE_PORTAL_HOST': 'oteryn.com', 'OTERYN_EDGE_PORTAL_SITE': 'oteryn.com',
            'OTERYN_EDGE_WWW_SITE': 'www.oteryn.com', 'OTERYN_EDGE_API_SITE': 'api.oteryn.com',
            'OTERYN_EDGE_LOGIN_HOST': 'login.oteryn.com', 'OTERYN_EDGE_GATEWAY_HOST': 'gateway.oteryn.com',
            'OTERYN_EDGE_GAME_HOST': 'game.oteryn.com', 'OTERYN_EDGE_NATIVE_HOST': 'native.invalid',
            'OTERYN_EDGE_GAME2_HOST': 'game2.invalid',
        }
        text = CADDYFILE.read_text()
        self.assertEqual(set(PLACEHOLDER.findall(text)), set(defaults.items()))
        self.assertEqual(text.count('{$'), len(PLACEHOLDER.findall(text)))
        sites = re.findall(r'(?m)^([a-z][^\s{(]*(?:, [^\s{]+)*) \{\n', served_text())
        self.assertEqual(sites, ['oteryn.com', 'www.oteryn.com', 'gateway.oteryn.com, login.oteryn.com',
                                 'api.oteryn.com', 'http://:9080', 'game.oteryn.com'])
        # Production passes no name, so only the defaults apply there.
        self.assertNotIn('OTERYN_EDGE', (HERE / 'edge.compose.yml').read_text())
        overlay = (HERE / 'edge-test.compose.yml').read_text()
        # `:?` makes Compose refuse an unset or empty name before it creates anything.
        names = {key for key in defaults if key.endswith('_HOST')} - {'OTERYN_EDGE_NATIVE_HOST', 'OTERYN_EDGE_GAME2_HOST'} | {'OTERYN_EDGE_API_HOST'}
        self.assertIn('\n      OTERYN_EDGE_NATIVE_HOST: ${OTERYN_EDGE_NATIVE_HOST:-native.invalid}\n', overlay)
        self.assertIn('\n      OTERYN_EDGE_GAME2_HOST: ${OTERYN_EDGE_GAME2_HOST:-game2.invalid}\n', overlay)
        self.assertEqual(set(re.findall(r'(?m)^      ([A-Z_]+): \$\{\1:\?[^}]+\}$', overlay)), names)
        self.assertEqual(set(re.findall(r'(?m)^      (\w+_SITE): (\S+)\$\{(\w+):\?[^}]+\}$', overlay)), {
            ('OTERYN_EDGE_PORTAL_SITE', 'http://', 'OTERYN_EDGE_PORTAL_HOST'),
            ('OTERYN_EDGE_WWW_SITE', 'http://www.', 'OTERYN_EDGE_PORTAL_HOST'),
            ('OTERYN_EDGE_API_SITE', 'http://', 'OTERYN_EDGE_API_HOST')})
        self.assertRegex(overlay, r'(?m)^    mem_limit: 256m$')

    def test_only_a_test_edge_answers_404_for_every_other_name(self):
        test = (HERE / 'edge-test.Caddyfile').read_text()
        lines = [line for line in test.splitlines() if line and not line.startswith('#')]
        self.assertEqual(lines, ['import /etc/caddy/Caddyfile',
                                 '{$OTERYN_EDGE_GAME2_SITE:http://game2.invalid} {',
                                 '\timport no_robots', '\trespond 404', '}',
                                 'http:// {', '\trespond 404', '}', 'https:// {', '\trespond 404', '}'])
        redirect = (HERE / 'edge-test-redirect.Caddyfile').read_text()
        lines = [line for line in redirect.splitlines() if line and not line.startswith('#')]
        self.assertEqual(lines, [
            'import /etc/caddy/edge-test.Caddyfile', '{$OTERYN_EDGE_REDIRECT_SITES} {',
            '\theader Cache-Control no-store', '\tredir https://{$OTERYN_EDGE_PORTAL_HOST}{uri} 302', '}'])
        # A site without a host name is a catch-all; production has none.
        self.assertNotRegex(CADDYFILE.read_text(), r'(?m)^(?:https?://|:\d+)[ ,]')
        base = (HERE / 'edge.compose.yml').read_text()
        self.assertNotIn('edge-test', base)

    def test_every_proxy_to_the_portal_overwrites_the_client_address(self):
        text = served_text()
        site = text[text.index('\ngateway.oteryn.com, login.oteryn.com {'):]
        site = site[:site.index('\n}\n')]
        self.assertIn('\treverse_proxy platform:8081 {\n\t\theader_up X-Forwarded-For {client_ip}\n\t}', site)
        self.assertEqual(text.count('platform:8081'), 1)
        # {client_ip} is the peer itself unless the peer is this one tunnel address.
        self.assertEqual(re.findall(r'(?m)^\t\ttrusted_proxies.*$', text),
                         ['\t\ttrusted_proxies static 172.18.0.20', '\t\ttrusted_proxies_strict'])

    def test_a_test_edge_serves_the_tunnel_names_without_a_certificate(self):
        names = {f'OTERYN_EDGE_{role}_HOST': f'test-{role.lower()}.oteryn.com'
                 for role in ('PORTAL', 'API', 'LOGIN', 'GATEWAY', 'GAME')}
        merged = json.loads(subprocess.run(
            ['docker', 'compose', '-f', HERE / 'edge.compose.yml', '-f', HERE / 'edge-test.compose.yml',
             'config', '--format', 'json'], check=True, capture_output=True, text=True,
            env={**{key: value for key, value in os.environ.items() if not key.startswith('OTERYN_')},
                 **names}).stdout)
        served = PLACEHOLDER.sub(
            lambda match: merged['services']['edge']['environment'][match[1]], CADDYFILE.read_text())
        sites = re.findall(r'(?m)^([a-z][^\s{(]*(?:, [^\s{]+)*) \{\n', served)
        # Caddy manages a certificate for every site address without http://.
        self.assertEqual(sites, [
            'http://test-portal.oteryn.com', 'http://www.test-portal.oteryn.com',
            'test-gateway.oteryn.com, test-login.oteryn.com', 'http://test-api.oteryn.com',
            'http://:9080', 'test-game.oteryn.com'])
        self.assertIn('redir https://test-portal.oteryn.com{uri} 308', served)
        self.assertIn('Canonical: https://test-portal.oteryn.com/', served)

    def test_no_configuration_adds_a_second_certificate_authority(self):
        # The Game client trusts one root. Caddy's default issuer is Let's Encrypt alone
        # and gains a second CA only from an email address or an explicit issuer.
        for name in ('Caddyfile', 'edge-test.Caddyfile', 'edge-test-redirect.Caddyfile'):
            with self.subTest(name=name):
                self.assertNotRegex((HERE / name).read_text(), r'(?m)^\s*(?:email|acme_ca|cert_issuer|issuer|tls\s+\S*@\S*)\b')

    def test_a_test_edge_refuses_a_wrong_name_before_caddy_starts(self):
        overlay = (HERE / 'edge-test.compose.yml').read_text()
        script = overlay.split('    command:\n      - |\n', 1)[1].replace('$$', '$')
        names = {f'OTERYN_EDGE_{role}_HOST': f'test-{role.lower()}.oteryn.com'
                 for role in ('PORTAL', 'API', 'LOGIN', 'GATEWAY', 'GAME')}
        with tempfile.TemporaryDirectory() as temporary:
            caddy = Path(temporary) / 'caddy'
            caddy.write_text('#!/bin/sh\necho "caddy $*"\necho "$OTERYN_EDGE_REDIRECT_SITES"\n'
                             'test -z "$OTERYN_EDGE_GAME2_SITE" || echo "game2 $OTERYN_EDGE_GAME2_SITE"\n')
            caddy.chmod(0o755)

            def start(changes):
                return subprocess.run(['sh', '-ec', script], capture_output=True, text=True,
                                      env={'PATH': f'{temporary}:/usr/bin:/bin', 'OTERYN_EDGE_REDIRECT_HOSTS': '',
                                           'OTERYN_EDGE_NATIVE_HOST': 'native.invalid',
                                           'OTERYN_EDGE_GAME2_HOST': 'game2.invalid', **names, **changes})

            result = start({})
            self.assertEqual((result.returncode, result.stdout), (
                0, 'caddy run --config /etc/caddy/edge-test.Caddyfile --adapter caddyfile\n\n'), result.stderr)
            for hosts, sites in (('oteryn.com', 'http://oteryn.com'),
                                 ('oteryn.com,www.oteryn.com', 'http://oteryn.com, http://www.oteryn.com')):
                result = start({'OTERYN_EDGE_REDIRECT_HOSTS': hosts})
                self.assertEqual((result.returncode, result.stdout), (
                    0, f'caddy run --config /etc/caddy/edge-test-redirect.Caddyfile --adapter caddyfile\n{sites}\n'),
                    result.stderr)
            # A test name keeps its own site, and no name is served twice.
            for value in (*names.values(), 'www.test-portal.oteryn.com', 'oteryn.com,oteryn.com', ' ', ',',
                          'oteryn.com,', ',oteryn.com', 'oteryn.com,,www.oteryn.com', 'oteryn.com www.oteryn.com',
                          'oteryn.com, www.oteryn.com', 'https://oteryn.com', 'oteryn.com:80', '*.oteryn.com', '*',
                          'Oteryn.com', 'localhost', 'oteryn.com {', 'oteryn.com\nwww.oteryn.com', '-oteryn.com'):
                with self.subTest(redirect=value):
                    result = start({'OTERYN_EDGE_REDIRECT_HOSTS': value})
                    self.assertEqual((result.returncode, result.stdout), (78, ''))
            # The second Game name gets its site, and is held to the rules of the others.
            result = start({'OTERYN_EDGE_GAME2_HOST': 'test-game-pvp.oteryn.com'})
            self.assertEqual((result.returncode, result.stdout.splitlines()[-1]),
                             (0, 'game2 test-game-pvp.oteryn.com'), result.stderr)
            for value in ('', 'game.oteryn.com', 'localhost', 'A.oteryn.com', 'a.oteryn.com b.oteryn.com',
                          'www.test-portal.oteryn.com', *names.values()):
                with self.subTest(game2=value):
                    result = start({'OTERYN_EDGE_GAME2_HOST': value})
                    self.assertEqual((result.returncode, result.stdout), (78, ''))
            result = start({'OTERYN_EDGE_GAME2_HOST': 'test-game-pvp.oteryn.com',
                            'OTERYN_EDGE_REDIRECT_HOSTS': 'test-game-pvp.oteryn.com'})
            self.assertEqual((result.returncode, result.stdout), (78, ''))
            # Only the login name, whose certificate this edge keeps, can be relayed.
            self.assertEqual(start({'OTERYN_EDGE_NATIVE_HOST': names['OTERYN_EDGE_LOGIN_HOST']}).returncode, 0)
            for value in ('', names['OTERYN_EDGE_GATEWAY_HOST'], 'login.oteryn.com', 'other.oteryn.com'):
                with self.subTest(native=value):
                    result = start({'OTERYN_EDGE_NATIVE_HOST': value})
                    self.assertEqual((result.returncode, result.stdout), (78, ''))
            for other in ('test-portal.oteryn.com', 'www.test-portal.oteryn.com'):
                result = start({'OTERYN_EDGE_API_HOST': other})
                self.assertEqual((result.returncode, result.stdout), (78, ''))
            for key in names:
                for value in ('', 'oteryn.com', 'game.oteryn.com', 'login.oteryn.com', 'localhost', 'https://a.oteryn.com', 'a.oteryn.com:443', 'A.oteryn.com',
                              'a..oteryn.com', '.oteryn.com', 'a.oteryn.com.', '-a.oteryn.com',
                              'a-.oteryn.com', 'a.oteryn.com b.oteryn.com', 'a.oteryn.com {', 'a.oteryn.com\nb.c'):
                    with self.subTest(key=key, value=value):
                        result = start({key: value})
                        self.assertEqual((result.returncode, result.stdout), (78, ''))

    def test_runtime_compose_keeps_the_game_listener_private_at_the_relay_address(self):
        compose = (HERE / 'game-runtime.compose.yml').read_text()
        game = compose.split('\n  ops:\n', 1)[0]
        self.assertNotIn('ports:', game)
        self.assertNotIn('7172:7172', compose)
        self.assertIn('ipv4_address: ' + GAME_UPSTREAM.split(':')[0], game)
        second = (HERE / 'game-runtime-2.compose.yml').read_text()
        self.assertNotIn('ports:', second)
        self.assertIn('ipv4_address: ' + GAME2_UPSTREAM.split(':')[0], second)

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
        text = served_text()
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
        text = served_text()
        apex = text[text.index('\noteryn.com {'):]
        apex = apex[:apex.index('\n}\n')]
        block = apex[apex.index('\thandle /.well-known/security.txt {\n'):]
        self.assertIn('\t\t\tContact: mailto:security@oteryn.com\n', block)
        self.assertIn('\t\t\tCanonical: https://oteryn.com/.well-known/security.txt\n', block)
        expires = re.search(r'\t\t\tExpires: (\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ)\n', block).group(1)
        self.assertGreater(expires, time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime()))
        self.assertLess(block.index('security.txt {'), apex.index('reverse_proxy platform:8080'))

    def test_every_site_is_kept_out_of_indexes_before_launch(self):
        text = served_text()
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
        text = served_text()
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
        block = block.replace(GAME2_UPSTREAM, f'127.0.0.1:{self.native_server(GAME_ALPN)}')
        block = block.replace(NATIVE_UPSTREAM, f'127.0.0.1:{self.native_server()}')
        block = block.replace('{\n', '{\n\tadmin off\n\tskip_install_trust\n\tlocal_certs\n'
                              f'\thttp_port {self.http}\n\thttps_port {self.https}\n', 1)
        config = self.directory / 'Caddyfile'
        config.write_text(block + '\n\nsite.oteryn.test {\n\ttls internal\n\trespond "http-app"\n}\n')
        environment = dict(os.environ, OTERYN_EDGE_NATIVE_HOST='site2.oteryn.test',
                           OTERYN_EDGE_GAME2_HOST='game2.oteryn.test',
                           XDG_DATA_HOME=str(self.directory / 'data'),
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

    def native_server(self, alpn='http/1.1'):
        """A second TLS 1.3 server, for a name relayed to another listener."""
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.minimum_version = ssl.TLSVersion.TLSv1_3
        context.set_alpn_protocols([alpn])
        context.load_cert_chain(self.cert, self.key)
        listener = socket.create_server(('127.0.0.1', 0))
        self.addCleanup(listener.close)

        def serve():
            while True:
                try:
                    raw, _ = listener.accept()
                except OSError:
                    return
                try:
                    with context.wrap_socket(raw, server_side=True) as tls:
                        tls.sendall(b'PORTAL')
                except (OSError, ssl.SSLError):
                    pass

        threading.Thread(target=serve, daemon=True).start()
        return listener.getsockname()[1]

    def test_the_native_name_is_relayed_raw_except_for_certificate_challenges(self):
        # The certificate is the upstream's own one, so the edge did not terminate TLS.
        context = ssl.create_default_context(cafile=str(self.cert))
        context.minimum_version = ssl.TLSVersion.TLSv1_3
        context.check_hostname = False
        for alpn in (['http/1.1'], ['h2', 'http/1.1'], []):
            with self.subTest(alpn=alpn), self.connect('site2.oteryn.test', alpn, context) as tls:
                self.assertEqual(tls.version(), 'TLSv1.3')
                self.assertEqual(tls.recv(6), b'PORTAL')
        for name, alpn in (('site2.oteryn.test', ['acme-tls/1']), ('site.oteryn.test', ['http/1.1'])):
            with self.subTest(name=name), self.assertRaises((ssl.SSLError, OSError)):
                with self.connect(name, alpn, context) as tls:
                    tls.recv(6)
        self.assertEqual(self.seen_alpn, [])

    def test_the_second_game_name_reaches_only_its_own_node(self):
        context = ssl.create_default_context(cafile=str(self.cert))
        context.minimum_version = ssl.TLSVersion.TLSv1_3
        context.check_hostname = False
        with self.connect('game2.oteryn.test', [GAME_ALPN], context) as tls:
            self.assertEqual(tls.recv(6), b'PORTAL')
        self.assertEqual(self.seen_alpn, [])
        with self.connect(GAME_HOST, [GAME_ALPN], context) as tls:
            self.assertEqual(tls.recv(4), b'GAME')
        for alpn in (['http/1.1'], ['acme-tls/1']):
            with self.subTest(alpn=alpn), self.assertRaises((ssl.SSLError, OSError)):
                with self.connect('game2.oteryn.test', alpn, context) as tls:
                    tls.recv(6)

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
class TestHostEdge(unittest.TestCase):
    NAMES = {'OTERYN_EDGE_PORTAL_HOST': 'test.oteryn.com', 'OTERYN_EDGE_PORTAL_SITE': 'http://test.oteryn.com',
             'OTERYN_EDGE_WWW_SITE': 'http://www.test.oteryn.com',
             'OTERYN_EDGE_API_SITE': 'http://test-api.oteryn.com',
             'OTERYN_EDGE_LOGIN_HOST': 'test-login.oteryn.com',
             'OTERYN_EDGE_GATEWAY_HOST': 'test-gateway.oteryn.com',
             'OTERYN_EDGE_GAME_HOST': 'test-game.oteryn.com'}
    PRODUCTION = ('oteryn.com', 'www.oteryn.com', 'api.oteryn.com', 'login.oteryn.com',
                  'gateway.oteryn.com', 'game.oteryn.com', 'staff.oteryn.com')

    REDIRECT = {'OTERYN_EDGE_REDIRECT_SITES': 'http://oteryn.com, http://www.oteryn.com'}

    def config(self, root, main, name='edge-test.Caddyfile'):
        """The test host's configuration in `root`, importing `main` as the edge's Caddyfile."""
        (root / 'Caddyfile').write_text(main)
        for file in ('edge-test.Caddyfile', 'edge-test-redirect.Caddyfile'):
            (root / file).write_text((HERE / file).read_text().replace('import /etc/caddy/', f'import {root}/'))
        return root / name

    def test_a_redirect_adds_only_plain_http_hosts(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            plain, redirect = (json.loads(subprocess.run(
                [os.environ['OTERYN_EDGE_CADDY'], 'adapt', '--config',
                 str(self.config(root, CADDYFILE.read_text(), name)), '--adapter', 'caddyfile'],
                env={**os.environ, **self.NAMES, **self.REDIRECT}, check=True, capture_output=True, text=True).stdout)
                for name in ('edge-test.Caddyfile', 'edge-test-redirect.Caddyfile'))

        def served(adapted, listen):
            server, = (server for server in adapted['apps']['http']['servers'].values() if server['listen'] == [listen])
            return server

        # TLS, the game relay and every certificate are as without the redirect.
        self.assertEqual(served(plain, ':443'), served(redirect, ':443'))
        self.assertEqual(plain['apps'].get('tls'), redirect['apps'].get('tls'))
        added = [route for route in served(redirect, ':80')['routes'] if route not in served(plain, ':80')['routes']]
        self.assertEqual([route['match'] for route in added], [[{'host': ['oteryn.com', 'www.oteryn.com']}]])
        self.assertNotIn('match', served(redirect, ':80')['routes'][-1])

    def test_the_adapted_configuration_names_no_production_host(self):
        with tempfile.TemporaryDirectory() as temporary:
            config = self.config(Path(temporary), CADDYFILE.read_text())
            adapted = json.loads(subprocess.run(
                [os.environ['OTERYN_EDGE_CADDY'], 'adapt', '--config', str(config), '--adapter', 'caddyfile'],
                env={**os.environ, **self.NAMES}, check=True, capture_output=True, text=True).stdout)
        hosts = {}
        for server in adapted['apps']['http']['servers'].values():
            for route in server.get('routes', ()):
                for match in route.get('match', ()):
                    hosts.setdefault(tuple(server['listen']), set()).update(match.get('host', ()))
        self.assertEqual(hosts[':443',], {'test-login.oteryn.com', 'test-gateway.oteryn.com', 'test-game.oteryn.com'})
        self.assertEqual(hosts[':80',], {'test.oteryn.com', 'www.test.oteryn.com', 'test-api.oteryn.com',
                                         'game2.invalid'})
        for server in adapted['apps']['http']['servers'].values():
            if server['listen'] in ([':80'], [':443']):
                last = server['routes'][-1]
                self.assertNotIn('match', last)
                self.assertIn('404', json.dumps(last))
        text = json.dumps(adapted)
        for name in self.PRODUCTION:
            self.assertNotIn(f'"{name}"', text)
        # No automation policy means Caddy's default issuer, Let's Encrypt, for every name.
        self.assertNotIn('issuers', text)
        self.assertNotIn('policies', json.dumps(adapted['apps'].get('tls')))

    def test_a_second_game_name_gets_a_certificate_site_only_when_it_is_set(self):
        name = 'test-game-pvp.oteryn.com'
        with tempfile.TemporaryDirectory() as temporary:
            config = self.config(Path(temporary), CADDYFILE.read_text())
            adapted = json.loads(subprocess.run(
                [os.environ['OTERYN_EDGE_CADDY'], 'adapt', '--config', str(config), '--adapter', 'caddyfile'],
                env={**os.environ, **self.NAMES, 'OTERYN_EDGE_GAME2_HOST': name, 'OTERYN_EDGE_GAME2_SITE': name},
                check=True, capture_output=True, text=True).stdout)
        server, = (server for server in adapted['apps']['http']['servers'].values() if server['listen'] == [':443'])
        self.assertIn(name, {host for route in server['routes'] for match in route.get('match', ())
                             for host in match.get('host', ())})
        self.assertIn(GAME2_UPSTREAM, json.dumps(server['listener_wrappers']))
        self.assertNotIn('game2.invalid', json.dumps(adapted))

    def test_other_names_get_404_or_no_handshake_and_never_reach_a_backend(self):
        self.foreign_names('edge-test.Caddyfile', ())

    def test_only_the_configured_names_are_redirected_and_only_over_http(self):
        self.foreign_names('edge-test-redirect.Caddyfile', ('oteryn.com', 'www.oteryn.com'))

    def foreign_names(self, file, redirected):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            http_port, https = free_port(), free_port()
            reached = []

            class Upstream(BaseHTTPRequestHandler):
                def do_GET(self):
                    reached.append(self.path)
                    self.send_response(200)
                    self.end_headers()
                    self.wfile.write(json.dumps(self.headers.get_all('X-Forwarded-For')).encode())

                def log_message(self, *args):
                    pass

            upstream = ThreadingHTTPServer(('127.0.0.1', 0), Upstream)
            threading.Thread(target=upstream.serve_forever, daemon=True).start()
            self.addCleanup(upstream.server_close)
            self.addCleanup(upstream.shutdown)
            game = socket.create_server(('127.0.0.1', 0))
            self.addCleanup(game.close)
            game.settimeout(0.5)
            address = f'127.0.0.1:{upstream.server_port}'
            config = self.config(root, CADDYFILE.read_text().replace('platform:8080', address)
                                 .replace('platform:8081', address)
                                 .replace(GAME_UPSTREAM, f'127.0.0.1:{game.getsockname()[1]}')
                                 .replace('{\n', '{\n\tadmin off\n\tskip_install_trust\n\tlocal_certs\n'
                                          f'\thttp_port {http_port}\n\thttps_port {https}\n', 1), file)
            environment = dict(os.environ, **self.NAMES, **self.REDIRECT, XDG_DATA_HOME=str(root / 'data'),
                               XDG_CONFIG_HOME=str(root / 'config'))
            with (root / 'edge.log').open('w') as log:
                process = subprocess.Popen(
                    [os.environ['OTERYN_EDGE_CADDY'], 'run', '--config', str(config), '--adapter', 'caddyfile'],
                    env=environment, stdout=log, stderr=log)
                try:
                    wait_listening(https)
                    wait_listening(http_port)
                    # The configured name works, and a forged address does not pass.
                    status, _, body = PortalMaintenance.request(
                        https, 'test-login.oteryn.com', '/v1/login', headers='X-Forwarded-For: 203.0.113.9\r\n')
                    self.assertEqual((status, json.loads(body)), (200, ['127.0.0.1']))
                    self.assertEqual(reached, ['/v1/login'])

                    for host in redirected:
                        for path in ('/', '/pl/news?page=2&q=a%20b', '//evil.example/x'):
                            with self.subTest(redirect=host, path=path):
                                connection = http.client.HTTPConnection('127.0.0.1', http_port, timeout=10)
                                connection.request('GET', path, headers={
                                    'Host': host, 'X-Forwarded-Host': 'evil.example', 'X-Forwarded-Proto': 'https'})
                                response = connection.getresponse()
                                self.assertEqual(
                                    (response.status, response.getheader('Location'), response.getheader('Cache-Control')),
                                    (302, 'https://test.oteryn.com' + path, 'no-store'))
                                self.assertIsNone(response.getheader('Strict-Transport-Security'))
                                connection.close()
                    others = [name for name in self.PRODUCTION if name not in redirected]
                    for host in (*others, '127.0.0.1', '192.0.2.1', None):
                        with self.subTest(http=host):
                            with socket.create_connection(('127.0.0.1', http_port), timeout=10) as plain:
                                line = 'GET / HTTP/1.0\r\n' if host is None else f'GET / HTTP/1.1\r\nHost: {host}\r\n'
                                plain.sendall((line + 'Connection: close\r\n\r\n').encode())
                                self.assertRegex(plain.recv(64), rb'^HTTP/1\.[01] 404 ')

                    context = ssl._create_unverified_context()
                    for name in (*self.PRODUCTION, None):
                        for alpn in ('http/1.1', GAME_ALPN):
                            context.set_alpn_protocols([alpn])
                            with self.subTest(tls=name, alpn=alpn), self.assertRaises((ssl.SSLError, OSError)):
                                with socket.create_connection(('127.0.0.1', https), timeout=10) as raw:
                                    context.wrap_socket(raw, server_hostname=name).close()
                    # A test name in the handshake does not open another Host.
                    context.set_alpn_protocols(['http/1.1'])
                    with socket.create_connection(('127.0.0.1', https), timeout=10) as raw:
                        with context.wrap_socket(raw, server_hostname='test-login.oteryn.com') as tls:
                            tls.sendall(b'GET /v1/login HTTP/1.1\r\nHost: oteryn.com\r\nConnection: close\r\n\r\n')
                            self.assertRegex(tls.recv(64), rb'^HTTP/1\.1 404 ')
                    self.assertEqual(reached, ['/v1/login'])
                    with self.assertRaises(TimeoutError):
                        game.accept()
                finally:
                    process.terminate()
                    process.wait(timeout=10)
            issued = {path.stem for path in (root / 'data').rglob('*.crt')}
            self.assertFalse(issued & set(self.PRODUCTION), issued)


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
                    client = self.headers.get_all('X-Forwarded-For')
                    self.wfile.write(json.dumps(client).encode() if self.path == '/v1/login' else self.path.encode())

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
                    # A header that the client sent never reaches the gateway.
                    for forged in ('X-Forwarded-For: 203.0.113.9\r\n',
                                   'X-Forwarded-For: 203.0.113.9\r\nX-Forwarded-For: 203.0.113.8\r\n'):
                        _, _, body = self.request(https, 'login.oteryn.com', '/v1/login', source='127.0.0.2',
                                                  headers=forged)
                        self.assertEqual(json.loads(body), ['127.0.0.2'])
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
    def request(port, host, path, *, method='GET', source='127.0.0.1', headers=''):
        context = ssl._create_unverified_context()
        context.set_alpn_protocols(['http/1.1'])
        deadline = time.monotonic() + 10
        while True:
            try:
                with socket.create_connection(('127.0.0.1', port), timeout=5, source_address=(source, 0)) as raw:
                    with context.wrap_socket(raw, server_hostname=host) as tls:
                        tls.sendall(f'{method} {path} HTTP/1.1\r\nHost: {host}\r\n{headers}Connection: close\r\n\r\n'.encode())
                        response = http.client.HTTPResponse(tls)
                        response.begin()
                        return response.status, response.headers, response.read().decode()
            except ssl.SSLError:
                if time.monotonic() >= deadline:
                    raise
                time.sleep(0.1)


if __name__ == '__main__':
    unittest.main()
