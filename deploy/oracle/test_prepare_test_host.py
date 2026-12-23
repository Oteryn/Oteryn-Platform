"""prepare-test-host.py creates what staging-deploy.py accepts, once, and shows no value."""
import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import shutil
import socket
import stat
import subprocess
import tempfile
import threading
import time
import unittest
from unittest.mock import Mock, patch

HERE = Path(__file__).resolve().parent
PEERS = ('game-lcfa.test-game.oteryn.com', 'game-commands')
ARGUMENTS = ('--internal-name', 'portal.test-host.internal', *PEERS)


def load(filename):
    spec = importlib.util.spec_from_file_location(filename.replace('-', '_'), HERE / f'{filename}.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class PrepareTestHost(unittest.TestCase):
    def setUp(self):
        self.host = load('prepare-test-host')
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name) / 'oteryn-staging'
        self.production = Path(temporary.name) / 'actions'
        # The suite also runs without root: record ownership instead of setting it.
        self.owners = {}
        self.addCleanup(os.umask, os.umask(0o022))
        for target, attribute, value in (
            (self.host, 'ROOT', self.root), (self.host, 'PRODUCTION_STATE', self.production),
            (self.host, 'ROOT_UID', os.geteuid()), (self.host.os, 'geteuid', lambda: 0),
            (self.host.os, 'chown', lambda path, uid, gid: self.owners.update({Path(path).name: (uid, gid)})),
        ):
            patcher = patch.object(target, attribute, value)
            patcher.start()
            self.addCleanup(patcher.stop)

    def prepare(self, *arguments):
        output = io.StringIO()
        with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
            code = self.host.main(arguments or ARGUMENTS)
        return code, output.getvalue()

    def snapshot(self):
        return {path: (path.lstat().st_ino, path.lstat().st_mode, path.lstat().st_mtime_ns,
                       path.read_bytes() if path.is_file() else None)
                for path in self.root.rglob('*')}

    def test_creates_every_file_with_its_owner_and_mode_and_prints_only_paths(self):
        self.assertEqual((load('prepare-test-host').PORTAL_UID, load('prepare-test-host').ROOT_UID), (10001, 0))
        code, output = self.prepare('--native-name', 'test-login.oteryn.com', *ARGUMENTS)
        self.assertEqual(code, 0, output)
        portal, root = (10001, 10001), None
        expected = {
            'character-services-tls': (0o755, root), 'character-services-state': (0o755, root),
            'character-services-state/custody': (0o700, portal),
            'character-services-state/witness': (0o700, portal),
            'character-services-ca': (0o700, root), 'character-services-ca/ca.key': (0o600, root),
            'game-peers': (0o700, root),
            'character-services-tls/ca.crt': (0o644, root),
            **{f'character-services-tls/{name}.crt': (0o644, root) for name in ('internal', 'native')},
            **{f'character-services-tls/{name}': (0o400, portal) for name in (
                'internal.key', 'native.key', 'gateway-token', 'gateway-token.sha256',
                'admission-wrapping.key')},
            **{f'game-peers/{peer}.crt': (0o644, root) for peer in PEERS},
            **{f'game-peers/{peer}.key': (0o600, root) for peer in PEERS},
        }
        actual = {str(path.relative_to(self.root)): (stat.S_IMODE(path.lstat().st_mode), self.owners.get(path.name))
                  for path in self.root.rglob('*')}
        self.assertEqual(actual, expected)
        self.assertEqual(stat.S_IMODE(self.root.stat().st_mode), 0o700)
        # Every line is one state and one path.
        self.assertEqual({line.split(' ', 1)[1].strip() for line in output.splitlines()},
                         {str(self.root), *(str(self.root / name) for name in expected)})
        tls = self.root / 'character-services-tls'
        token = (tls / 'gateway-token').read_bytes()
        self.assertRegex(token.decode(), r'\A[A-Za-z0-9_-]{43}\Z')
        # gateway/src/config.rs trims a final newline; admission/http.rs hashes the bearer.
        self.assertEqual((tls / 'gateway-token.sha256').read_text(), hashlib.sha256(token).hexdigest() + '\n')
        self.assertEqual(len((tls / 'admission-wrapping.key').read_bytes()), 32)
        for secret in (token.decode(), hashlib.sha256(token).hexdigest(), 'BEGIN'):
            self.assertNotIn(secret, output)

    def test_certificates_verify_for_their_single_name_and_purpose(self):
        self.assertEqual(self.prepare()[0], 0)
        tls, game = self.root / 'character-services-tls', self.root / 'game-peers'
        self.assertFalse((tls / 'native.key').exists())
        for path, name, purpose, other in (
            (tls / 'internal.crt', 'portal.test-host.internal', 'sslserver', 'sslclient'),
            *((game / f'{peer}.crt', peer, 'sslclient', 'sslserver') for peer in PEERS),
        ):
            with self.subTest(name=name):
                def verify(purpose):
                    return subprocess.run(['openssl', 'verify', '-x509_strict', '-purpose', purpose,
                                           '-verify_hostname', name, '-CAfile', str(tls / 'ca.crt'), str(path)],
                                          capture_output=True).returncode
                self.assertEqual(verify(purpose), 0)
                self.assertNotEqual(verify(other), 0)
                san = subprocess.run(['openssl', 'x509', '-in', str(path), '-noout', '-ext', 'subjectAltName'],
                                     capture_output=True, text=True, check=True).stdout
                self.assertEqual([line.strip() for line in san.splitlines()[1:] if line.strip()], [f'DNS:{name}'])
                public = [subprocess.run(['openssl', *command], capture_output=True, check=True).stdout for command in (
                    ['x509', '-in', str(path), '-noout', '-pubkey'],
                    ['pkey', '-in', str(path.with_suffix('.key')), '-pubout'])]
                self.assertEqual(*public)

    def readme_values(self, staging):
        """The README's test-host command and character-services.env values."""
        section = (HERE / 'README.md').read_text().split('\n## Test host\n', 1)[1]
        command = re.search(r'prepare-test-host\.py ((?:[^`]*?\\\n)*[^`]*?)\n *```', section)[1]
        rows = dict(re.findall(r'(?m)^\| `([A-Z_0-9]+)` \| `([^`]+)` \|$', section))
        mounted = staging.CHARACTER_TLS_DIRECTORY
        # Everything the table leaves to its text: files, switches and the issuer.
        values = rows | {
            'OTERYN_INTERNAL_TLS_CERT_FILE': f'{mounted}/internal.crt',
            'OTERYN_INTERNAL_TLS_KEY_FILE': f'{mounted}/internal.key',
            'OTERYN_INTERNAL_TLS_CLIENT_CA_FILE': f'{mounted}/ca.crt',
            'GATEWAY_NATIVE_LOGIN_ENABLED': 'true', 'OTERYN_PLATFORM_BASE_URL': 'http://127.0.0.1:8091',
            staging.GATEWAY_TOKEN: f'{mounted}/gateway-token',
            staging.GATEWAY_HASH: f'{mounted}/gateway-token.sha256',
        }
        return command.replace('\\\n', ' ').split(), rows, values

    def configured(self, staging, values, network='172.18.0.0/16 ', edge=True, tunnel=False):
        """Runs configure() over the files prepare-test-host.py wrote."""
        def metadata(path, key):
            info = path.lstat()
            uid, gid = self.owners.get(path.name, (0, 0))
            return Mock(st_mode=info.st_mode, st_size=info.st_size, st_uid=uid, st_gid=gid)

        real = staging.run

        def run(args, **kwargs):
            if args[0] == 'docker':
                self.assertEqual(args[:3], ['docker', 'network', 'inspect'])
                self.assertEqual(args[-1], 'oteryn-oracle_private')
                return Mock(returncode=network is None, stdout=(network or '').encode())
            return real(args, **kwargs)

        directory = self.root / 'configured'
        directory.mkdir(exist_ok=True)
        with patch.object(staging, 'ROOT', self.root), patch.object(staging, 'run', side_effect=run), \
                patch.object(staging, 'host_architecture', return_value='amd64'), \
                patch.object(staging, 'host_settings', return_value=(False, {}, edge, tunnel)), \
                patch.object(staging, 'character_services_environment', return_value=values), \
                patch.object(staging, 'staging_character_metadata', side_effect=metadata):
            staging.configure(directory, 'a' * 40)
        return directory

    def test_the_edge_reaches_only_the_relay_and_the_gateway_trusts_only_the_relay(self):
        staging = load('staging-deploy')
        arguments, rows, values = self.readme_values(staging)
        self.assertEqual(self.prepare(*arguments)[0], 0)
        directory = self.configured(staging, values)
        with patch.object(staging, 'ROOT', HERE):
            merged = json.loads(staging.compose(directory, 'config', '--format', 'json', output=True,
                                                env={'COMPOSE_PROFILES': 'character-services,edge-tunnel'}))
        services = merged['services']
        self.assertEqual({name for name, service in services.items() if 'edge' in (service.get('networks') or {})},
                         {'character-services'})
        relay = services['character-services']
        self.assertEqual(set(relay['networks']), {'net', 'ingress', 'edge'})
        self.assertEqual(relay['networks']['edge'], {
            'ipv4_address': '172.18.0.12', 'aliases': ['platform', arguments[1]]})
        self.assertEqual(merged['networks']['edge']['name'], 'oteryn-oracle_private')
        self.assertTrue(merged['networks']['edge']['external'])
        # The Caddyfile sends the login and gateway names to this alias and port.
        self.assertIn('reverse_proxy platform:8081', (HERE / 'Caddyfile').read_text())
        self.assertEqual(set(relay['environment']['STAGING_CHARACTER_SERVICES_PORTS'].split(',')), {'8081', '8443'})
        # The gateway port has no other way in, not even from host loopback.
        self.assertEqual({(port['host_ip'], str(port['published'])) for port in relay['ports']},
                         {('127.0.0.1', '8443')})
        # The gateway trusts one address, the relay's own on the internal network.
        gateway = services['staging-gateway']['environment']
        self.assertEqual(gateway['GATEWAY_TRUSTED_PROXIES'], relay['networks']['net']['ipv4_address'])
        self.assertEqual(gateway['GATEWAY_TRUSTED_PROXIES'], '172.21.255.251')
        self.assertNotIn('TRUSTED_PROXIES', gateway)
        self.assertEqual(services['portal-public']['environment']['TRUSTED_PROXIES'], '172.21.255.250')
        # Only the generated configuration can set it, never the host file.
        self.assertFalse({'GATEWAY_TRUSTED_PROXIES', 'TRUSTED_PROXIES'} & staging.CHARACTER_KEYS)
        self.assertNotIn('TRUSTED_PROXIES', (directory / staging.CHARACTER_GATEWAY_ENV).read_text())
        # The relay program is the one in staging.compose.yml plus the source check.
        plain = json.loads(staging.run(
            ['docker', 'compose', '-f', str(HERE / 'staging.compose.yml'), '--project-directory', str(directory),
             '--env-file', str(directory / 'compose.env'), '--profile', 'character-services',
             'config', '--format', 'json'], cwd=directory, output=True))['services']
        self.assertNotIn('GATEWAY_TRUSTED_PROXIES', plain['staging-gateway']['environment'])
        check = ("    if (port === 8081 && client.remoteAddress !== '172.18.0.10') {\n"
                 '      client.destroy();\n      return;\n    }\n')
        (program,), (original,) = relay['command'], plain['character-services']['command']
        self.assertEqual(program.count(check), 1)
        self.assertEqual(program.replace(check, ''), original)
        self.assertEqual(relay['entrypoint'], plain['character-services']['entrypoint'])
        self.assertIn('ipv4_address: 172.18.0.10', (HERE / 'edge.compose.yml').read_text())

        # Without the setting nothing of it remains, the loopback port is back and
        # Docker is not asked about the network.
        path = directory / staging.CHARACTER_COMPOSE
        attached = json.loads(path.read_text())
        listener = attached['services']['character-services']
        del attached['networks'], listener['networks'], listener['command']
        del attached['services']['staging-gateway']['environment']
        listener['ports'].append('127.0.0.1:8081:8081')
        with patch.object(staging, 'edge_attachment', side_effect=AssertionError):
            self.configured(staging, values, edge=False)
        self.assertEqual(path.read_text(), json.dumps(attached) + '\n')

    @unittest.skipUnless(shutil.which('node'), 'node is not installed')
    def test_the_relay_carries_the_gateway_port_for_the_edge_only(self):
        staging = load('staging-deploy')
        with socket.socket() as first, socket.socket() as second:
            for probe in (first, second):
                probe.bind(('127.0.0.1', 0))
            gateway, internal = (probe.getsockname()[1] for probe in (first, second))
        # Stand-ins on loopback: relay .1, edge .2, portal .3, Game .4.
        program = staging.EDGE_RELAY
        for old, new in (('8081', str(gateway)), ('172.18.0.10', '127.0.0.2'),
                         ('portal-public', '127.0.0.3'), ('0.0.0.0', '127.0.0.1')):
            self.assertEqual(program.count(old), 1, old)
            program = program.replace(old, new)
        accepted = []

        def serve(listener, port):
            while True:
                try:
                    connection, _ = listener.accept()
                except OSError:
                    return
                accepted.append(port)
                with connection:
                    connection.sendall(b'portal:' + connection.recv(64))

        for port in (gateway, internal):
            listener = socket.create_server(('127.0.0.3', port))
            self.addCleanup(listener.close)
            threading.Thread(target=serve, args=(listener, port), daemon=True).start()
        relay = subprocess.Popen(['node', '-e', program], env={
            'PATH': os.environ['PATH'], 'STAGING_CHARACTER_SERVICES_PORTS': f'{gateway},{internal}'})
        self.addCleanup(relay.wait, 10)
        self.addCleanup(relay.kill)

        def answer(port, source):
            deadline = time.monotonic() + 20
            while True:
                try:
                    connection = socket.create_connection(('127.0.0.1', port), 5, source_address=(source, 0))
                    break
                except ConnectionRefusedError:
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(0.05)
            with connection:
                try:
                    connection.sendall(b'hello')
                    return connection.recv(64)
                except ConnectionError:
                    return b''

        self.assertEqual(answer(gateway, '127.0.0.2'), b'portal:hello')
        for source in ('127.0.0.1', '127.0.0.4', '127.0.0.3'):
            with self.subTest(source=source):
                self.assertEqual(answer(gateway, source), b'')
        # A refused connection never reached the portal.
        self.assertEqual(accepted, [gateway])
        for source in ('127.0.0.1', '127.0.0.2', '127.0.0.4'):
            with self.subTest(source=source):
                self.assertEqual(answer(internal, source), b'portal:hello')

    def origins(self, public='https://test.oteryn.com', admin='https://test-staff.oteryn.com'):
        for name, value in (('public-origin', public), ('admin-origin', admin)):
            (self.root / name).unlink(missing_ok=True)
            if value:
                (self.root / name).write_text(value + '\n')

    def merged(self, staging, directory):
        with patch.object(staging, 'ROOT', HERE):
            return json.loads(staging.compose(directory, 'config', '--format', 'json', output=True,
                                              env={'COMPOSE_PROFILES': 'character-services'}))

    def test_the_cloudflared_of_the_host_reaches_only_the_public_portal(self):
        staging = load('staging-deploy')
        arguments, _, values = self.readme_values(staging)
        self.assertEqual(self.prepare(*arguments)[0], 0)
        self.origins()
        # The same generated passwords both times, so only the setting differs.
        with patch.object(staging.secrets, 'token_urlsafe', return_value='x' * 43):
            for edge in (False, True):
                before = self.merged(staging, self.configured(staging, values, edge=edge))
                after = self.merged(staging, self.configured(staging, values, edge=edge, tunnel=True))
                with self.subTest(edge=edge):
                    self.check_host_tunnel(staging, before, after)
                    self.assertEqual('GATEWAY_TRUSTED_PROXIES' in json.dumps(after), edge)

    def check_host_tunnel(self, staging, before, after):
        portal = after['services']['portal-public']
        self.assertEqual(portal['networks']['tunnel'], {'ipv4_address': '172.31.254.3'})
        self.assertNotIn('ports', portal)
        # The portal keeps everything it had: files, networks and every other variable.
        added = {'OTERYN_TRUSTED_PROXY_MODE', 'OTERYN_TRUSTED_TUNNEL_PEER', 'OTERYN_TEST_SERVER_NOTICE'}
        was = before['services']['portal-public']
        self.assertEqual({**portal, 'environment': None, 'networks': None},
                         {**was, 'environment': None, 'networks': None})
        self.assertEqual({key for key in portal['environment'].keys() | was['environment'].keys()
                          if portal['environment'].get(key) != was['environment'].get(key)}, added)
        self.assertEqual({**portal['networks'], 'tunnel': None}, {**was['networks'], 'tunnel': None})
        self.assertEqual(portal['environment']['OTERYN_TRUSTED_PROXY_MODE'], 'cloudflare-tunnel')
        self.assertEqual(portal['environment']['OTERYN_TEST_SERVER_NOTICE'], 'true')
        self.assertNotIn('OTERYN_TEST_SERVER_NOTICE', json.dumps(before))
        self.assertEqual(json.dumps(after).count('OTERYN_TEST_SERVER_NOTICE'), 1)
        self.assertEqual(portal['environment']['OTERYN_PUBLIC_ORIGIN'], 'https://test.oteryn.com')
        self.assertEqual(portal['environment']['OTERYN_ADMIN_HOST'], 'test-staff.oteryn.com')
        network = after['networks']['tunnel']
        # The one trusted peer is the address that this network has on the host.
        config, = network['ipam']['config']
        self.assertEqual((config['subnet'], config['gateway'], config['ip_range']),
                         ('172.31.254.0/29', '172.31.254.1', '172.31.254.4/30'))
        self.assertEqual(portal['environment']['OTERYN_TRUSTED_TUNNEL_PEER'], config['gateway'])
        self.assertTrue(network['internal'])
        self.assertEqual(network['driver_opts'], {'com.docker.network.bridge.gateway_mode_ipv4': 'nat'})
        self.assertEqual({name for name, service in after['services'].items()
                          if 'tunnel' in (service.get('networks') or {})}, {'portal-public'})
        # Every other service and network is as without the setting.
        for section, name in (('services', 'portal-public'), ('networks', 'tunnel')):
            self.assertEqual({key: value for key, value in before[section].items() if key != name},
                             {key: value for key, value in after[section].items() if key != name})
        self.assertEqual(before['networks']['tunnel']['driver_opts'],
                         {'com.docker.network.bridge.gateway_mode_ipv4': 'isolated'})
        # No token, so no connector to start or to wait for.
        with patch.object(staging, 'ROOT', self.root):
            self.assertEqual(staging.tunnel_environment(), {})

    def test_the_host_tunnel_is_refused_without_origins_or_with_a_token(self):
        staging = load('staging-deploy')
        for origins in ((None, None), ('https://test.oteryn.com', None), (None, 'https://test-staff.oteryn.com'),
                        ('https://test.oteryn.com', 'https://test.oteryn.com')):
            self.root.mkdir(exist_ok=True)
            self.origins(*origins)
            with self.subTest(origins=origins), self.assertRaisesRegex(staging.Refusal, '-origin'):
                self.configured(staging, {}, edge=False, tunnel=True)
        self.origins()
        self.configured(staging, {}, edge=False, tunnel=True)
        (self.root / 'tunnel-token').touch()
        with self.assertRaisesRegex(staging.Refusal, 'tunnel-token'):
            self.configured(staging, {}, edge=False, tunnel=True)

    def test_only_the_edge_publishes_a_port_outside_the_host(self):
        staging = load('staging-deploy')
        arguments, _, values = self.readme_values(staging)
        self.assertEqual(self.prepare(*arguments)[0], 0)
        self.origins()
        directory = self.configured(staging, values, tunnel=True)
        with patch.object(staging, 'ROOT', HERE):
            stacks = [json.loads(staging.compose(directory, '--profile', '*', 'config', '--format', 'json',
                                                 output=True))]
        names = {f'OTERYN_EDGE_{role}_HOST': f'test-{role.lower()}.oteryn.com'
                 for role in ('PORTAL', 'API', 'LOGIN', 'GATEWAY', 'GAME')}
        for files in (('edge.compose.yml', 'edge-test.compose.yml'), ('game-runtime.compose.yml',),
                      ('game-db.compose.yml',)):
            command = ['docker', 'compose']
            for file in files:
                command += ['-f', str(HERE / file)]
            stacks.append(json.loads(staging.run(
                [*command, '--profile', '*', 'config', '--no-env-resolution', '--format', 'json'],
                cwd=HERE, env=names, output=True)))
        published = {(stack['name'], port.get('host_ip', '0.0.0.0'), str(port.get('published')))
                     for stack in stacks for service in stack['services'].values()
                     for port in service.get('ports', ())}
        self.assertEqual({entry for entry in published if entry[1] != '127.0.0.1'},
                         {('oteryn-oracle-edge', '0.0.0.0', '443'), ('oteryn-oracle-edge', '0.0.0.0', '80')})
        self.assertIn(('oteryn-staging', '127.0.0.1', '18080'), published)
        self.assertFalse([name for stack in stacks for name, service in stack['services'].items()
                          if service.get('network_mode') == 'host'])

    def test_the_readme_values_pass_every_check(self):
        staging = load('staging-deploy')
        arguments, rows, values = self.readme_values(staging)
        self.assertEqual(arguments[0], '--internal-name')
        self.assertLessEqual(set(rows), staging.CHARACTER_KEYS)
        self.assertEqual(self.prepare(*arguments)[0], 0)
        identities = [identity for _, identity in staging.character_identities(rows)]
        # Each peer certificate is used for exactly one purpose.
        self.assertCountEqual(identities, arguments[2:])
        self.assertEqual({name.split('.', 1)[1] for name in arguments[1:]}, {'test.oteryn.internal'})
        self.configured(staging, values)
        with patch.object(staging, 'store_catalogue', return_value=None):
            self.assertEqual(staging.store_profile(values)[0]['PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED'], 'true')

    def test_the_edge_setting_is_refused_before_the_teardown_when_it_cannot_work(self):
        staging = load('staging-deploy')
        arguments, _, values = self.readme_values(staging)
        self.assertEqual(self.prepare(*arguments)[0], 0)
        gateway, certificate = 'GATEWAY_LISTEN_ADDR', 'OTERYN_INTERNAL_TLS_CERT_FILE'
        for changes, network, message in (
            ({}, None, 'Docker network'), ({}, '', 'Docker network'), ({}, '172.19.0.0/16 ', 'Docker network'),
            ({gateway: '0.0.0.0:18081'}, '172.18.0.0/16 ', gateway),
            ({'GATEWAY_NATIVE_LOGIN_ENABLED': 'false'}, '172.18.0.0/16 ', gateway),
            ({certificate: f'{staging.CHARACTER_TLS_DIRECTORY}/gateway.txt'}, '172.18.0.0/16 ', certificate),
        ):
            (self.root / 'character-services-tls/gateway.txt').write_text('not a certificate')
            (self.root / 'character-services-tls/gateway.txt').chmod(0o644)
            with self.subTest(changes=changes, network=network), \
                    self.assertRaisesRegex(staging.Refusal, message):
                self.configured(staging, values | changes, network)
        for missing in ({}, {'OTERYN_LCFA_ENABLED': 'false'}):
            with self.subTest(missing=missing), self.assertRaisesRegex(staging.Refusal, 'missing'):
                self.configured(staging, missing)
        # The production portal answers to the same name on that network.
        with patch.object(staging, 'PRODUCTION_STATE', self.root), \
                self.assertRaisesRegex(staging.Refusal, 'production host'):
            self.configured(staging, values)

    def test_the_edge_setting_refuses_a_certificate_name_that_could_hide_a_service(self):
        staging = load('staging-deploy')
        arguments, _, values = self.readme_values(staging)
        self.assertEqual(self.prepare('--internal-name', 'portal-public', *arguments[2:])[0], 0)
        with self.assertRaisesRegex(staging.Refusal, 'exactly one lower-case DNS name'):
            self.configured(staging, values)

    def test_the_deploy_accepts_the_files(self):
        self.assertEqual(self.prepare('--native-name', 'test-login.oteryn.com', *ARGUMENTS)[0], 0)
        staging = load('staging-deploy')

        def metadata(path, key):
            info = path.lstat()
            uid, gid = self.owners.get(path.name, (0, 0))
            return Mock(st_mode=info.st_mode, st_size=info.st_size, st_uid=uid, st_gid=gid)

        mounted = staging.CHARACTER_TLS_DIRECTORY
        with patch.object(staging, 'ROOT', self.root), \
                patch.object(staging, 'staging_character_metadata', side_effect=metadata):
            overlay = staging.character_compose({
                'OTERYN_INTERNAL_TLS_BIND': '0.0.0.0:9443',
                'OTERYN_INTERNAL_TLS_CERT_FILE': f'{mounted}/internal.crt',
                'OTERYN_INTERNAL_TLS_KEY_FILE': f'{mounted}/internal.key',
                'OTERYN_INTERNAL_TLS_CLIENT_CA_FILE': f'{mounted}/ca.crt',
                'OTERYN_NATIVE_TLS_BIND': '0.0.0.0:9444',
                'OTERYN_NATIVE_TLS_CERT_FILE': f'{mounted}/native.crt',
                'OTERYN_NATIVE_TLS_KEY_FILE': f'{mounted}/native.key',
                'GATEWAY_NATIVE_LOGIN_ENABLED': 'true', 'GATEWAY_LISTEN_ADDR': '0.0.0.0:8081',
                'OTERYN_PLATFORM_BASE_URL': 'http://127.0.0.1:8091',
                staging.GATEWAY_TOKEN: f'{mounted}/gateway-token',
                staging.GATEWAY_HASH: f'{mounted}/gateway-token.sha256',
                staging.WRAPPING_KEY: f'{mounted}/admission-wrapping.key',
                staging.CUSTODY: f'{staging.CHARACTER_STATE_DIRECTORY}/custody/signing.snapshot',
                staging.WITNESS: f'{staging.CHARACTER_STATE_DIRECTORY}/witness',
            })
        self.assertEqual(len(overlay['services']['portal-public']['volumes']), 9)

    def test_a_second_run_changes_nothing_and_can_add_a_peer(self):
        self.assertEqual(self.prepare()[0], 0)
        before = self.snapshot()
        code, output = self.prepare()
        self.assertEqual(code, 0)
        self.assertNotIn('created', output)
        self.assertEqual(self.snapshot(), before)
        self.assertEqual(self.prepare(*ARGUMENTS, 'game-restore')[0], 0)
        after = self.snapshot()
        self.assertEqual({path.name for path in after.keys() - before.keys()}, {'game-restore.crt', 'game-restore.key'})
        self.assertEqual({path: after[path] for path in before if path.is_file()},
                         {path: before[path] for path in before if path.is_file()})

    def test_half_a_pair_or_an_unsafe_directory_is_refused(self):
        self.assertEqual(self.prepare()[0], 0)
        tls = self.root / 'character-services-tls'
        for path in (tls / 'ca.crt', self.root / 'character-services-ca/ca.key', tls / 'internal.key',
                     tls / 'gateway-token.sha256', self.root / f'game-peers/{PEERS[0]}.crt'):
            with self.subTest(path=path.name):
                saved = path.with_name('saved')
                path.rename(saved)
                code, output = self.prepare()
                self.assertEqual(code, 1)
                self.assertIn('exists without', output)
                self.assertFalse(path.exists())
                saved.rename(path)
        tls.chmod(0o775)
        self.assertEqual(self.prepare()[0], 1)
        tls.chmod(0o755)
        moved = self.root / 'moved'
        tls.rename(moved)
        tls.symlink_to(moved)
        self.assertEqual(self.prepare()[0], 1)

    def test_refuses_production_other_users_and_wrong_names(self):
        self.production.mkdir()
        code, output = self.prepare()
        self.assertEqual((code, self.root.exists()), (1, False))
        self.assertIn('production host', output)
        self.production.rmdir()
        with patch.object(self.host.os, 'geteuid', return_value=1000):
            self.assertEqual(self.prepare()[0], 1)
        self.assertEqual(self.prepare(*ARGUMENTS, PEERS[0])[0], 1)
        for value in ('', '../x', 'Game', 'a/b', '.hidden', 'a..b', '-a', 'a b', 'a' * 64, 'a.' * 64 + 'a'):
            for arguments in ((*ARGUMENTS, value), ('--internal-name', value, 'peer')):
                with self.subTest(arguments=arguments), self.assertRaises(SystemExit):
                    self.prepare(*arguments)
        self.assertFalse(self.root.exists())


if __name__ == '__main__':
    unittest.main()
