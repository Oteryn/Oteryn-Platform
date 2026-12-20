"""Exercise the actual workflow shell before its host SSH boundary."""
import fcntl
import json
import os
import re
from pathlib import Path
import subprocess
import tempfile
import unittest

WORKFLOW = Path(__file__).resolve().parents[2] / '.github/workflows/oracle-operations.yml'


class RunnerBoundary(unittest.TestCase):
    def test_manual_platform_preflight_precedes_writer_stop(self):
        script = Path(__file__).with_name('prepare-platform.sh').read_text().splitlines()
        config = script.index('"${compose[@]}" config --quiet')
        detect = script.index('installed=$("${compose[@]}" ps --all --quiet platform)')
        preflight = script.index('"${compose[@]}" run --rm -T --no-deps worker "$preflight"')
        stop = script.index('"${compose[@]}" stop platform worker')
        migrate = script.index('"${compose[@]}" run --rm -T --no-deps migrate')
        self.assertLess(config, detect)
        self.assertLess(detect, preflight)
        self.assertIn('preflight=check-signup-legal-upgrade', script[detect:preflight])
        self.assertIn('    preflight=check-signup-legal', script[detect:preflight])
        self.assertLess(preflight, stop)
        self.assertLess(stop, migrate)

    def test_manual_web_asset_refusal_leaves_writers_running(self):
        original = Path(__file__).with_name('prepare-platform.sh').read_text()
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            source = root / 'source'
            oracle = source / 'deploy/oracle'
            rust = source / 'portal-rs'
            host = root / 'host'
            oracle.mkdir(parents=True)
            rust.mkdir()
            host.mkdir()
            (rust / 'Dockerfile').touch()
            (oracle / 'public-platform.compose.yml').touch()
            (oracle / 'prepare-platform-witness.sh').touch()
            (oracle / 'maintenance.py').write_bytes(Path(__file__).with_name('maintenance.py').read_bytes())
            secrets = host / 'platform-secrets'
            secrets.mkdir()
            for name in ('gateway-token', 'gateway-token.sha256'):
                (secrets / name).touch()
            for name in ('platform.env', 'platform-migrate.env'):
                (host / name).touch(mode=0o600)
            # Redirect the host identity and paths to a disposable fixture.
            script = root / 'prepare-platform.sh'
            script.write_text(original.replace('ROOT=/opt/oteryn-oracle', f'ROOT="{host}"')
                              .replace('$EUID == 0', f'$EUID == {os.geteuid()}')
                              .replace("'0 600'", f"'{os.geteuid()} 600'"))
            docker = root / 'docker'
            docker.write_text(r'''#!/bin/bash
if [[ $1 == network ]]; then exit 0; fi
while [[ $1 != config && $1 != ps && $1 != run && $1 != stop && $1 != up ]]; do shift; done
printf '%s\n' "$*" >> "$COMMANDS"
if [[ $* == 'config --format json worker' ]]; then
    printf '%s\n' "$WORKER_CONFIG"
elif [[ $* == 'ps --all --quiet platform' ]]; then
    printf '%s' "$INSTALLED"
elif [[ $* == 'run --rm -T --no-deps platform check-image' ]]; then
    cat > "$OVERRIDE"
    exit "$ASSET_STATUS"
fi
''')
            docker.chmod(0o755)
            commands, override = root / 'commands', root / 'override.yml'
            environment = dict(os.environ, PATH=str(root) + ':' + os.environ['PATH'],
                               COMMANDS=str(commands), OVERRIDE=str(override),
                               WORKER_CONFIG='{"services":{"worker":{"environment":{'
                               '"OTERYN_ACCOUNT_EMAIL_CHANGE":"true",'
                               '"OTERYN_SMTP_FROM":"security@example.invalid"}}}}')
            for installed, legal in (('existing', 'check-signup-legal'),
                                     ('', 'check-signup-legal-upgrade')):
                for asset_status in (0, 1):
                    with self.subTest(existing=bool(installed), asset_status=asset_status):
                        commands.write_text('')
                        result = subprocess.run(
                            ['bash', str(script), str(source)], capture_output=True, text=True,
                            env=dict(environment, INSTALLED=installed, ASSET_STATUS=str(asset_status)),
                        )
                        self.assertEqual(result.returncode, asset_status, result.stderr)
                        steps = commands.read_text().splitlines()
                        self.assertEqual(steps[:2], [
                            'config --quiet', 'run --rm -T --no-deps platform check-image',
                        ])
                        self.assertIn('networks: !reset []', override.read_text())
                        self.assertIn('network_mode: none', override.read_text())
                        if asset_status:
                            self.assertEqual(len(steps), 2)
                        else:
                            self.assertEqual(steps[2:], [
                                'config --format json worker',
                                'ps --all --quiet platform', f'run --rm -T --no-deps worker {legal}',
                                'stop platform worker', 'run --rm -T --no-deps migrate',
                                'up -d --no-deps platform worker gateway', 'ps',
                            ])

            for config, error in (
                ('{"services":{"worker":{"environment":{"OTERYN_ACCOUNT_EMAIL_CHANGE":"true"}}}}',
                 'OTERYN_SMTP_FROM'),
                ('invalid JSON', 'Could not resolve the retained worker environment'),
            ):
                with self.subTest(config=config):
                    commands.write_text('')
                    result = subprocess.run(
                        ['bash', str(script), str(source)], capture_output=True, text=True,
                        env=dict(environment, INSTALLED='existing', ASSET_STATUS='0', WORKER_CONFIG=config),
                    )
                    self.assertEqual(result.returncode, 1)
                    self.assertIn(error, result.stderr)
                    self.assertNotIn('stop ', commands.read_text())
                    self.assertNotIn('up ', commands.read_text())

    def test_manual_prepare_selects_first_install_and_serializes_writer_changes(self):
        with tempfile.TemporaryDirectory() as temporary:
            host = Path(temporary)
            checkout = host / 'source'
            oracle = checkout / 'deploy/oracle'
            oracle.mkdir(parents=True)
            (checkout / 'portal-rs').mkdir()
            (checkout / 'portal-rs/Dockerfile').touch()
            (oracle / 'public-platform.compose.yml').touch()
            (oracle / 'prepare-platform-witness.sh').touch()
            (oracle / 'maintenance.py').write_bytes(Path(__file__).with_name('maintenance.py').read_bytes())
            for name in ('platform.env', 'platform-migrate.env'):
                path = host / name
                path.touch(mode=0o600)
            secrets = host / 'platform-secrets'
            secrets.mkdir()
            for name in ('gateway-token', 'gateway-token.sha256'):
                (secrets / name).touch()

            # Map the host prerequisites to the isolated fixture. The script
            # still executes its real mode selection and stop/migrate/start logic.
            script = Path(__file__).with_name('prepare-platform.sh').read_text()
            script = (script.replace('[[ $EUID == 0 ]]', '[[ $EUID == "$UID" ]]')
                      .replace("== '0 600'", '== "$UID 600"')
                      .replace('ROOT=/opt/oteryn-oracle', 'ROOT="$TEST_HOST"'))
            docker = host / 'docker'
            docker.write_text("""#!/usr/bin/env bash
printf '%s %s\\n' "${OTERYN_ORACLE_FIRST_INSTALL-unset}" "$*" >> "$TEST_HOST/calls"
if [[ "$*" == *'config --format json worker' ]]; then
    echo '{"services":{"worker":{}}}'
fi
if [[ "$*" == *'ps --all --quiet platform' && "$TEST_INSTALLED" == yes ]]; then
    echo platform-id
fi
if [[ "$*" == *'worker check-signup-legal' && "$TEST_INSTALLED" == yes ]]; then
    exit 4
fi
""")
            docker.chmod(0o700)

            def prepare(installed):
                calls = host / 'calls'
                calls.write_text('')
                environment = dict(os.environ, PATH=str(host) + ':' + os.environ['PATH'],
                                   TEST_HOST=str(host), TEST_INSTALLED=installed,
                                   OTERYN_ORACLE_FIRST_INSTALL='1')
                output = subprocess.run(['bash', '-c', script, 'prepare-platform', str(checkout)],
                                        env=environment, capture_output=True)
                return output, calls.read_text().splitlines()

            fresh, calls = prepare('no')
            self.assertEqual(fresh.returncode, 0, fresh.stderr)
            self.assertTrue(any(line.startswith('1 ') and line.endswith('worker check-signup-legal-upgrade')
                                for line in calls))
            self.assertTrue(any(line.startswith('1 ') and line.endswith('run --rm -T --no-deps migrate')
                                for line in calls))
            self.assertTrue(any(line.startswith('0 ') and line.endswith('up -d --no-deps platform worker gateway')
                                for line in calls))
            installed, calls = prepare('yes')
            self.assertEqual(installed.returncode, 4, installed.stderr)
            self.assertTrue(calls[-1].startswith('0 ') and calls[-1].endswith('worker check-signup-legal'))
            with (host / 'prepare-platform.lock').open('a') as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                busy, calls = prepare('no')
                self.assertEqual(busy.returncode, 1)
                self.assertIn(b'Another Platform prepare is running.', busy.stderr)
                self.assertEqual(calls, [])

    def test_platform_witness_uses_a_durable_writable_mount(self):
        compose = Path(__file__).with_name('public-platform.compose.yml')
        environment = dict(os.environ, PLATFORM_IMAGE='platform:fixture', GATEWAY_IMAGE='gateway:fixture',
                           OTERYN_ORACLE_FIRST_INSTALL='1')
        with tempfile.TemporaryDirectory() as temporary:
            fixture = Path(temporary) / 'compose.yml'
            env_file = fixture.with_suffix('.env')
            env_file.touch()
            text = compose.read_text()
            for name in ('platform.env', 'platform-migrate.env'):
                text = text.replace('/opt/oteryn-oracle/' + name, str(env_file))
            fixture.write_text(text)
            result = subprocess.run(
                ['docker', 'compose', '-f', str(fixture), '--profile', 'migration', 'config', '--format', 'json'],
                env=environment, check=True, capture_output=True, text=True,
            )
        services = json.loads(result.stdout)['services']
        platform = services['platform']
        directory = Path(platform['environment']['GAME_AUTH_NATIVE_EVIDENCE_HIGH_WATER_DIRECTORY'])
        mounts = [mount for mount in platform['volumes'] if directory.is_relative_to(mount['target'])]
        self.assertEqual(len(mounts), 1)
        mount, = mounts
        self.assertEqual(mount['type'], 'bind')
        self.assertEqual(mount['source'], '/opt/oteryn-oracle/native-evidence-witness')
        self.assertFalse(mount.get('read_only', False))
        self.assertFalse(mount['bind'].get('create_host_path', False))
        self.assertIn('GAME_AUTH_NATIVE_EVIDENCE_HIGH_WATER_DIRECTORY', compose.with_name('README.md').read_text())
        for service in ('worker', 'migrate', 'gateway'):
            self.assertFalse(any(item['source'] == mount['source'] for item in services[service]['volumes']))
        for service in ('worker', 'migrate'):
            self.assertEqual(services[service]['environment']['OTERYN_ORACLE_FIRST_INSTALL'], '1')
        for service in ('platform', 'gateway'):
            self.assertNotIn('OTERYN_ORACLE_FIRST_INSTALL', services[service]['environment'])

    def test_reachable_alternative_docker_endpoint_stops_before_ssh(self):
        text = WORKFLOW.read_text()
        script = text.split('        run: |\n', 1)[1]
        script = '\n'.join(line[10:] for line in script.splitlines())
        # Identity/socket facts are separate invariants. Start at the endpoint
        # probe so the test host's own Docker socket cannot determine this case.
        script = script[script.index('if command -v docker'):]
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            stubs = {'uname': 'echo aarch64', 'id': 'echo 1001',
                     'docker': 'exit "${PROBE_DOCKER_RESULT:-0}"',
                     'ssh': 'touch "$SSH_BOUNDARY_MARKER"'}
            for name, body in stubs.items():
                path = directory / name
                path.write_text('#!/bin/sh\n' + body + '\n')
                path.chmod(0o755)
            environment = dict(os.environ, PATH=str(directory) + ':' + os.environ['PATH'],
                               ACTUAL_RUNNER_NAME='oteryn-oracle-platform',
                               EXPECTED_RUNNER_NAME='oteryn-oracle-platform',
                               OPERATION='status', SOURCE_SHA='',
                               DOCKER_HOST='tcp://unintended-daemon:2375',
                               SSH_BOUNDARY_MARKER=str(directory / 'ssh-called'))
            rejected = subprocess.run(['bash', '-c', script], env=environment, capture_output=True)
            self.assertNotEqual(rejected.returncode, 0)
            self.assertIn(b'unexpectedly controls', rejected.stderr)
            self.assertFalse((directory / 'ssh-called').exists())
            environment['PROBE_DOCKER_RESULT'] = '1'
            allowed = subprocess.run(['bash', '-c', script], env=environment, capture_output=True)
            self.assertEqual(allowed.returncode, 0, allowed.stderr)
            self.assertTrue((directory / 'ssh-called').exists())


class PrepareGameImage(unittest.TestCase):
    SCRIPT = Path(__file__).with_name('prepare-game.sh')

    def run_prepare(self, image):
        environment = {key: value for key, value in os.environ.items() if key != 'OTERYN_GAME_IMAGE'}
        if image is not None:
            environment['OTERYN_GAME_IMAGE'] = image
        return subprocess.run(['bash', str(self.SCRIPT)], env=environment, capture_output=True, text=True)

    def test_refuses_a_missing_or_malformed_image_before_any_host_effect(self):
        sha = 'a' * 40
        for image in (None, '', 'oteryn-game:77af046ce14c-arm64', 'oteryn-game:' + sha,
                      'oteryn-game:' + sha + '-amd64', 'other:' + sha + '-arm64',
                      'oteryn-game:' + sha.upper() + '-arm64', 'oteryn-game:' + sha + '-arm64 x'):
            with self.subTest(image=image):
                result = self.run_prepare(image)
                self.assertEqual(result.returncode, 2)
                self.assertIn('OTERYN_GAME_IMAGE', result.stderr)

    def test_control_holds_schema_create_only_while_migrate_runs(self):
        lines = self.SCRIPT.read_text().splitlines()
        grant = lines.index("game_sql 'GRANT CREATE ON SCHEMA public TO oteryn_game_control'")
        trap = lines.index('trap \'game_sql "REVOKE CREATE ON SCHEMA public FROM oteryn_game_control"; rm -f "$override"\' EXIT')
        migrate = lines.index('"${compose[@]}" --profile operations run --rm --no-deps migrate')
        revoke = lines.index("game_sql 'REVOKE CREATE ON SCHEMA public FROM oteryn_game_control'")
        self.assertLess(grant, trap)
        self.assertLess(trap, migrate)
        self.assertEqual(revoke, migrate + 1)
        self.assertEqual(lines[revoke + 1], 'trap \'rm -f "$override"\' EXIT')
        self.assertNotIn('CREATE ON SCHEMA', Path(__file__).with_name('prepare-game-db.py').read_text())

    def test_no_shipped_file_pins_a_game_image_for_the_first_install(self):
        self.assertNotIn('docker image inspect oteryn-game:', self.SCRIPT.read_text())
        runtime = Path(__file__).with_name('game-runtime.compose.yml').read_text()
        self.assertEqual(sum(line.startswith('    image: oteryn-game:') for line in runtime.splitlines()), 2)

    def test_game_inputs_come_from_the_image_not_the_host(self):
        runtime = Path(__file__).with_name('game-runtime.compose.yml').read_text()
        # Every bind or volume target, in short (src:target) or long (target:) form.
        targets = re.findall(r'(?m)^\s+- [^\s:]+:(/[^\s:]*)', runtime)
        targets += re.findall(r'(?m)^\s+target: (\S+)', runtime)
        self.assertTrue(targets)
        for target in targets:
            with self.subTest(target=target):
                self.assertFalse(target == '/opt/oteryn-game' or target.startswith('/opt/oteryn-game/'))
        # The image sets the gameplay manifest; the NPC pin is read from the image.
        self.assertNotIn('OTERYN_NATIVE_GAMEPLAY_MANIFEST:', runtime)
        self.assertIsNone(re.search(r'\b[0-9a-f]{64}\b', runtime))
        game = runtime.split('\n  ops:\n')[0]
        self.assertIn('--npc-data-project /opt/oteryn-game/npc-data/content/world', game)
        self.assertIn('--npc-data-sha256 "$$(cat /opt/oteryn-game/npc-data/PROJECT_SHA256)"', game)
        self.assertIn('exec /usr/local/bin/oteryn-game-server serve', game)
        self.assertNotIn('/srv/oteryn/game/run/npc-data', runtime)
        self.assertNotIn('/srv/oteryn/game/gameplay', runtime)


if __name__ == '__main__':
    unittest.main()
