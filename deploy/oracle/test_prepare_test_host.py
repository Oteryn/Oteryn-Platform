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
EUID = os.geteuid()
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
        patcher = patch.object(self.host, 'metadata', side_effect=self.recorded)
        patcher.start()
        self.addCleanup(patcher.stop)

    def recorded(self, path):
        info = path.lstat()
        return Mock(st_mode=info.st_mode, st_uid=self.owners.get(path.name, (info.st_uid,))[0])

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

    def test_every_certificate_has_its_own_subject_and_key(self):
        # Game refuses to start when two of its purposes share a subject or a key.
        arguments = self.readme_values(load('staging-deploy'))[0]
        self.assertEqual(self.prepare('--native-name', 'test-login.oteryn.com', *arguments)[0], 0)
        tls, game = self.root / 'character-services-tls', self.root / 'game-peers'
        issued = {arguments[1]: tls / 'internal.crt', 'test-login.oteryn.com': tls / 'native.crt',
                  **{peer: game / f'{peer}.crt' for peer in arguments[2:]}}
        self.assertEqual({path for path in self.root.rglob('*.crt')}, {tls / 'ca.crt', *issued.values()})

        def read(path, *what):
            return subprocess.run(['openssl', 'x509', '-in', str(path), '-noout', '-nameopt', 'RFC2253', *what],
                                  capture_output=True, text=True, check=True).stdout.strip()

        for name, path in issued.items():
            with self.subTest(name=name):
                self.assertEqual(read(path, '-subject'), f'subject=CN={name}')
        paths = [tls / 'ca.crt', *issued.values()]
        for what in ('-subject', '-pubkey'):
            self.assertEqual(len({read(path, what) for path in paths}), len(paths))

    def test_only_the_peers_are_reissued_when_their_files_are_moved_away(self):
        self.assertEqual(self.prepare()[0], 0)
        before = self.snapshot()
        old = self.root / 'game-peers-old'
        old.mkdir()
        for path in (self.root / 'game-peers').iterdir():
            path.rename(old / path.name)
        self.assertEqual(self.prepare()[0], 0)
        after = self.snapshot()
        for path in before:
            if path.is_file() or path.name in ('ca.crt', 'internal.crt'):
                with self.subTest(path=path.name):
                    self.assertEqual(before[path] == after[path], path.parent.name != 'game-peers')

    def readme_values(self, staging):
        """The README's test-host command and character-services.env values."""
        section = (HERE / 'README.md').read_text().split('\n## Test host\n', 1)[1]
        command = section.split('prepare-test-host.py ', 1)[1].split('```', 1)[0]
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
        """Runs configure() over the files prepare-test-host.py wrote, as the real user."""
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
        with patch.object(os, 'geteuid', return_value=EUID), \
                patch.object(staging, 'ROOT', self.root), patch.object(staging, 'run', side_effect=run), \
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
        with patch.object(staging, 'PRODUCTION_STATE', self.root), \
                self.assertRaisesRegex(staging.Refusal, 'tunnel is for a test host'):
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
                      ('game-runtime.compose.yml', 'game-runtime-2.compose.yml'),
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

    def test_the_edge_of_a_test_host_has_one_file_that_serves_only_test_names(self):
        section = (HERE / 'README.md').read_text().split('\n## Test host\n', 1)[1]
        command = section[section.index('   docker compose --project-directory /opt/oteryn-oracle'):]
        command = command[:command.index('```')]
        environment = section[section.index('   OTERYN_EDGE_PORTAL_HOST='):]
        environment = environment[:environment.index('```')].replace('   ', '')
        host = self.root.parent / 'oracle'
        host.mkdir()
        target = host / 'edge.compose.yml'
        clean = {key: value for key, value in os.environ.items() if not key.startswith('OTERYN_')}

        def create(text):
            (host / '.env').write_text(text)
            return subprocess.run(['sh', '-ec', command.replace('/opt/oteryn-oracle', str(host))],
                                  cwd=HERE.parent.parent, env=clean, capture_output=True, text=True).returncode

        # A missing or empty name leaves no file behind to start.
        for name in ('PORTAL', 'API', 'LOGIN', 'GATEWAY', 'GAME'):
            line = re.search(rf'(?m)^OTERYN_EDGE_{name}_HOST=.*\n', environment)[0]
            for wrong in ('', line.partition('=')[0] + '=\n'):
                with self.subTest(name=name, wrong=wrong):
                    self.assertNotEqual(create(environment.replace(line, wrong)), 0)
                    self.assertFalse(target.exists())
        self.assertEqual(create(environment), 0)
        (host / '.env').unlink()

        def edge(file, **names):
            return json.loads(subprocess.run(
                ['docker', 'compose', '-f', str(file), 'config', '--format', 'json'],
                env=clean | names, check=True, capture_output=True, text=True).stdout)

        # A plain start with this file, without .env, still has the test configuration.
        stack = edge(target)
        service = stack['services']['edge']
        self.assertEqual(stack['name'], 'oteryn-oracle-edge')
        self.assertEqual({key: value for key, value in service['environment'].items() if key.endswith('_HOST')}, {
            'OTERYN_EDGE_PORTAL_HOST': 'test.oteryn.com', 'OTERYN_EDGE_API_HOST': 'test-api.oteryn.com',
            'OTERYN_EDGE_LOGIN_HOST': 'test-login.oteryn.com', 'OTERYN_EDGE_GATEWAY_HOST': 'test-gateway.oteryn.com',
            'OTERYN_EDGE_GAME_HOST': 'test-game.oteryn.com', 'OTERYN_EDGE_NATIVE_HOST': 'native.invalid',
            'OTERYN_EDGE_GAME2_HOST': 'game2.invalid'})
        overlay = (HERE / 'edge-test.compose.yml').read_text().split('      - |\n', 1)[1]
        script = ''.join(line[8:] or '\n' for line in overlay.splitlines(True))
        self.assertEqual(service['command'], [script])
        self.assertEqual({(mount['source'], mount['target']) for mount in service['volumes'] if mount['type'] == 'bind'},
                         {(str(host / name), f'/etc/caddy/{name}')
                          for name in ('Caddyfile', 'edge-test.Caddyfile', 'edge-test-redirect.Caddyfile')})
        # The repository file alone needs an image that a test host never has.
        base = edge(HERE / 'edge.compose.yml')['services']['edge']['image']
        self.assertEqual(service['image'], base + '-test')
        self.assertIn(f'-t {service["image"]} deploy/oracle', section)
        self.assertNotRegex(section, re.escape(base) + r'(?!-test)')

    def test_the_readme_lets_the_supervisor_wait_for_the_mtls_listener(self):
        staging = load('staging-deploy')
        arguments, rows, values = self.readme_values(staging)
        self.assertEqual(self.prepare(*arguments)[0], 0)
        relay = self.merged(staging, self.configured(staging, values))['services']['character-services']
        section = (HERE / 'README.md').read_text().split('\n## Test host\n', 1)[1]
        listener = re.search(r'(?m)^   OTERYN_GAME_PORTAL_LISTENER=(\S+)$', section)[1]
        self.assertEqual(listener, relay['networks']['edge']['ipv4_address'] + ':'
                         + rows['OTERYN_INTERNAL_TLS_BIND'].rpartition(':')[2])
        # Production has no such setting, so its supervisor starts as before.
        self.assertNotIn('PORTAL_LISTENER', (HERE / 'oteryn-game.service').read_text())

    def test_the_readme_installs_the_database_timers_and_moves_the_content_before_a_start(self):
        section = (HERE / 'README.md').read_text().split('\n## Test host\n', 1)[1]
        steps = section.split('\n### Order of steps\n', 1)[1].split('\n### ', 1)[0]
        enabled, = re.findall(r'systemctl enable --now (.+)', steps)
        self.assertEqual(enabled.split(), ['oteryn-game-db-certificate.timer', 'oteryn-game-backup.timer'])
        for unit in enabled.split():
            service = unit.replace('.timer', '.service')
            script = re.search(r'/opt/oteryn-oracle/(\S+\.py)', (HERE / service).read_text())[1]
            for name in (unit, service, script):
                with self.subTest(installed=name):
                    self.assertIn(f'deploy/oracle/{name}', steps)
        release = section.split('\n### Later Game releases and image builds\n', 1)[1].split('\n### ', 1)[0]
        order = [release.index(text) for text in (
            'systemctl stop oteryn-game.service', 'systemctl start oteryn-game-backup.service',
            'prepare-game.sh\n', 'Set the World pin',
            'Set the content revision', 'ops content activate', 'systemctl start oteryn-game.service')]
        self.assertEqual(order, sorted(order))
        self.assertEqual(release.count('systemctl start oteryn-game.service'), 1)

    def test_release_replaces_only_two_images_after_backup(self):
        release = (HERE / 'README.md').read_text().split('### Later Game releases')[1]
        block = release.split('```sh\n')[1].split('```')[0]
        runtime = self.root.parent / 'game-runtime.compose.yml'
        block = block.replace('/opt/oteryn-oracle', str(runtime.parent)).replace('<40-hex sha>', 'b' * 40)
        commands = """docker() { :; }
systemctl() { echo "$1"; test "$1" != "$FAIL"; }
bash() { echo migrate; }
"""
        for count, fail in ((2, 'stop'), (2, 'start'), (1, ''), (3, ''), (2, '')):
            old = '    image: oteryn-game:old-amd64\n' * count
            runtime.write_text(old)
            result = subprocess.run(['bash', '-c', commands + block], capture_output=True, text=True,
                                    env={'PATH': os.environ['PATH'], 'FAIL': fail})
            success = count == 2 and not fail
            self.assertEqual(result.returncode == 0, success, result.stderr)
            if fail:
                self.assertNotIn('migrate', result.stdout)
            self.assertEqual(runtime.read_text(), old.replace('old', 'b' * 40) if success else old)

    def test_the_readme_blocks_the_private_paths_in_the_tunnel(self):
        section = (HERE / 'README.md').read_text().split('\n## Test host\n', 1)[1]
        path = section.split('` and the service `http_status:404`', 1)[0].rpartition('`')[2]
        for private in ('/metrics', '/metrics/x', '/release/worker', '/release/'):
            self.assertRegex(private, path)
        for public in ('/', '/pl/metrics', '/releases', '/metricsx', '/health/ready'):
            self.assertNotRegex(public, path)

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
        # The edge can relay the native listener, so it needs a name of its own.
        self.assertEqual(self.prepare('--native-name', 'test-login.oteryn.com', *arguments)[0], 0)
        mounted = staging.CHARACTER_TLS_DIRECTORY
        native = {'OTERYN_NATIVE_TLS_BIND': '0.0.0.0:9444',
                  'OTERYN_NATIVE_TLS_CERT_FILE': f'{mounted}/native.crt',
                  'OTERYN_NATIVE_TLS_KEY_FILE': f'{mounted}/native.key'}
        with self.assertRaisesRegex(staging.Refusal, 'missing OTERYN_NATIVE_TLS_HOST'):
            self.configured(staging, values | native)
        name = {'OTERYN_NATIVE_TLS_HOST': 'test-login.oteryn.com'}
        directory = self.configured(staging, values | native | name)
        services = json.loads((directory / staging.CHARACTER_COMPOSE).read_text())['services']
        self.assertEqual(services['portal']['environment']['OTERYN_NATIVE_TLS_HOST'], '')
        self.assertIn('9444', services['character-services']['environment']['STAGING_CHARACTER_SERVICES_PORTS'])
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

    def test_kept_listener_names_match(self):
        args = ['--native-name', 'native.example.test', *ARGUMENTS]
        self.assertEqual(self.prepare(*args)[0], 0)
        before = self.snapshot()
        for index in (1, 3):
            changed = args.copy()
            changed[index] = 'other.example.test'
            code, output = self.prepare(*changed)
            self.assertEqual(code, 1)
            self.assertIn('does not cover other.example.test', output)
            self.assertEqual(self.snapshot(), before)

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

    def test_a_kept_path_must_be_as_it_was_created(self):
        self.assertEqual(self.prepare('--native-name', 'test-login.oteryn.com', *ARGUMENTS)[0], 0)
        kept = [self.root, *(path for path in self.root.rglob('*'))]
        self.assertEqual(self.prepare('--native-name', 'test-login.oteryn.com', *ARGUMENTS)[0], 0)
        for path in kept:
            mode = stat.S_IMODE(path.lstat().st_mode)
            moved = path.with_name('moved')

            def refused(change):
                before = self.snapshot()
                code, output = self.prepare('--native-name', 'test-login.oteryn.com', *ARGUMENTS)
                with self.subTest(path=path.name, change=change):
                    self.assertEqual(code, 1, output)
                    self.assertIn(f'refused: {path} must be a ', output)
                    self.assertEqual(self.snapshot(), before)

            path.chmod(mode ^ 0o040)
            refused('mode')
            path.chmod(mode)
            with patch.dict(self.owners, {path.name: (4711, 4711)}):
                refused('owner')
            path.rename(moved)
            path.symlink_to(moved)
            refused('symlink')
            path.unlink()
            if moved.is_dir():
                path.touch(mode)
            else:
                path.mkdir(mode)
            path.chmod(mode)
            with patch.dict(self.owners, {path.name: self.owners.get(path.name, (EUID, EUID))}):
                refused('kind')
            path.unlink() if path.is_file() else path.rmdir()
            moved.rename(path)
        self.assertEqual(self.prepare('--native-name', 'test-login.oteryn.com', *ARGUMENTS)[0], 0)

    def test_the_longest_name_still_fits_the_certificate_subject(self):
        self.assertEqual(self.prepare(*ARGUMENTS, 'a.' * 31 + 'ab')[0], 0)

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
        # One name is one certificate subject, also across the server certificates.
        self.assertEqual(self.prepare(*ARGUMENTS, ARGUMENTS[1])[0], 1)
        self.assertEqual(self.prepare('--native-name', ARGUMENTS[1], *ARGUMENTS)[0], 1)
        for value in ('', '../x', 'Game', 'a/b', '.hidden', 'a..b', '-a', 'a b', 'a' * 64, 'a.' * 64 + 'a',
                      'a.' * 32 + 'a'):
            for arguments in ((*ARGUMENTS, value), ('--internal-name', value, 'peer')):
                with self.subTest(arguments=arguments), self.assertRaises(SystemExit):
                    self.prepare(*arguments)
        self.assertFalse(self.root.exists())


if __name__ == '__main__':
    unittest.main()
