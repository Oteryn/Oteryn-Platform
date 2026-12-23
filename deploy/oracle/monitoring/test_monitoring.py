"""Run with PyYAML installed and the pinned monitoring tools and Caddy on PATH."""
from contextlib import ExitStack, contextmanager, redirect_stderr
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
from io import StringIO
import json
import os
from pathlib import Path
import re
import shutil
import socket
import socketserver
import ssl
import subprocess
from tempfile import TemporaryDirectory
from threading import Thread
import time
import unittest
from unittest.mock import patch
import urllib.error
import urllib.parse
import urllib.request

HERE = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location('discord_forward', HERE / 'discord-forward.py')
discord = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(discord)
METRICS_TOKEN = 'synthetic-metrics-token'
WEBHOOK_TOKEN = 'synthetic-webhook-token'
EXTENDED_RANGES = '--enable-feature=promql-extended-range-selectors'


def eventually(query, timeout=20):
    deadline = time.monotonic() + timeout
    result = None
    while time.monotonic() < deadline:
        try:
            result = query()
            if result:
                return result
        except (OSError, urllib.error.HTTPError):
            pass
        time.sleep(0.05)
    raise AssertionError(f'condition did not converge; last result: {result!r}')


@contextmanager
def server(handler, cls=ThreadingHTTPServer):
    with cls(('127.0.0.1', 0), handler) as http:
        thread = Thread(target=http.serve_forever)
        thread.start()
        try:
            yield http
        finally:
            http.shutdown()
            thread.join()


def url(server, path=''):
    return f'http://127.0.0.1:{server.server_address[1]}{path}'


def request(server, path, *, headers=None, body=None):
    try:
        with urllib.request.urlopen(urllib.request.Request(url(server, path), data=body,
                                                          headers=headers or {}), timeout=2) as response:
            return response.status, response.read()
    except urllib.error.HTTPError as error:
        with error:
            return error.code, error.read()


@contextmanager
def daemon(directory, name, *args):
    with (directory / f'{name}.log').open('w+') as log:
        process = subprocess.Popen([name, *args], stdout=log, stderr=log)
        try:
            yield process
        except Exception:
            log.seek(0)
            print(log.read())
            raise
        finally:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)


def free_address():
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        return f'127.0.0.1:{sock.getsockname()[1]}'


class SilentHandler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass


class PortalFixture(SilentHandler):
    def do_GET(self):
        status, body = 404, b''
        if self.path in ('/healthz', '/static/css/tokens.css'):
            status = 200
        elif self.path == '/release/worker':
            status = self.server.worker_status
        elif self.path == '/metrics' and self.headers.get('Authorization') == f'Bearer {METRICS_TOKEN}':
            status, body = 200, b'portal_process_uptime_seconds 10\n'
            if self.server.database_signal is not None:
                body += f'portal_metrics_db_up {self.server.database_signal}\n'.encode()
        self.send_response(status)
        self.send_header('Content-Type', 'text/plain; version=0.0.4')
        self.end_headers()
        self.wfile.write(body)


class SmtpFixture(socketserver.StreamRequestHandler):
    def handle(self):
        self.connection.settimeout(3)
        self.wfile.write(b'220 submission.local ESMTP\r\n')
        if self.rfile.readline() != b'EHLO monitoring.invalid\r\n':
            return
        self.wfile.write(b'250-submission.local\r\n250-STARTTLS\r\n250 SIZE 1024\r\n')
        if self.rfile.readline() != b'STARTTLS\r\n':
            return
        self.wfile.write(b'220 Ready for TLS\r\n')
        with self.server.tls.wrap_socket(self.connection, server_side=True):
            pass


class OperationalAlertRules(unittest.TestCase):
    def test_operational_alert_fixtures(self):
        portal = '{job="portal"}'
        disk = '{job="oracle_disk",fstype="ext4",mountpoint="/"}'
        cdn = '{job="probe_http",service="cdn"}'
        webhook = ('{job="portal",route="/api/v1/payments/provider-webhook",'
                   'status_class="5xx"}')
        triage = 'docs/operations/INCIDENT_RECOVERY_RUNBOOK.md#alert-and-telemetry-triage'
        # Each case covers a healthy sample, a pending alert, firing, and recovery.
        cases = [
            ('PortalCharacterCommandStalled', 'warning', 'character-commands', {'job': 'portal'},
             [('portal_character_command_oldest_pending_age_seconds' + portal, '900 901x2 0')],
             '3m', '4m',
             'A character command has been waiting for a Game receipt for more than 15 minutes.',
             triage),
            ('PortalNativeAdmissionRateLimited', 'warning', 'native-admission', {'job': 'portal'},
             [('portal_native_admission_refusals_total' + portal, '0 60 120 180 180x4'),
              ('portal_native_admission_rate_limited' + portal, '0x8')],
             '3m', '8m', 'Native requests are repeatedly exceeding the shared issuer budget.', triage),
            ('PortalDiskSpaceLow', 'critical', 'disk',
             {'job': 'oracle_disk', 'fstype': 'ext4', 'mountpoint': '/'},
             [('node_filesystem_avail_bytes' + disk, '10 9x5 10'),
              ('node_filesystem_size_bytes' + disk, '100x7'),
              ('node_filesystem_avail_bytes' + disk.replace('ext4', 'tmpfs'), '1x7'),
              ('node_filesystem_size_bytes' + disk.replace('ext4', 'tmpfs'), '100x7')],
             '6m', '7m', 'An Oracle filesystem has less than 10% space available.',
             'docs/operations/INCIDENT_RECOVERY_RUNBOOK.md#read-status-and-isolate'),
            ('PortalPaymentWebhookFailures', 'critical', 'payments', {},
             [('portal_payment_webhook_failures_total' + portal, '0+1x5 5x15'),
              ('portal_http_requests_total' + webhook, '0+1x5 5x15'),
              ('portal_http_requests_total' + webhook.replace('5xx', '4xx'), '0+10x21')],
             '5m', '20m', 'The payment provider webhook is returning repeated server errors.',
             'docs/operations/PAYMENTS_SECURITY_FOUNDATION.md'),
            ('PortalContentImportFailed', 'warning', 'content', {'job': 'portal'},
             [('portal_content_import_failures_last_hour' + portal, '0 1x2 0')],
             '3m', '4m', 'A world content validation or publication failed within the last hour.',
             triage),
            ('PortalContentImportFailed', 'warning', 'content', {'job': 'portal'},
             [('portal_content_import_attempt_failed_last_hour' + portal, '0 1x2 0')],
             '3m', '4m', 'A world content validation or publication failed within the last hour.',
             triage),
            ('PortalCdnAssetUnavailable', 'warning', 'cdn', {'job': 'probe_http'},
             [('probe_success' + cdn, '1 0x2 1')],
             '3m', '4m', 'The public CDN probe could not fetch the portal stylesheet.', triage),
            ('PortalCdnAssetUnavailable', 'warning', 'cdn', {'job': 'probe_http'},
             [('probe_success' + cdn, '1 stale _ _ 1')],
             '3m', '4m', 'The public CDN probe could not fetch the portal stylesheet.', triage),
        ]
        tests = []
        for alert, severity, service, labels, series, firing, recovered, summary, runbook in cases:
            expected = {
                'exp_labels': {**labels, 'severity': severity, 'service': service},
                'exp_annotations': {
                    'summary': summary,
                    'runbook_url': 'https://github.com/Oteryn/Oteryn-Platform/blob/main/' + runbook,
                },
            }
            pending = f'{int(firing[:-1]) - 1}m'
            tests.append({
                'interval': '1m',
                'input_series': [{'series': name, 'values': values} for name, values in series],
                'alert_rule_test': [
                    {'eval_time': at, 'alertname': alert, 'exp_alerts': alerts}
                    for at, alerts in [('0m', []), (pending, []), (firing, [expected]), (recovered, [])]
                ],
            })

        webhook_alert = 'PortalPaymentWebhookFailures'
        expected_webhook = next(
            test['alert_rule_test'][2]['exp_alerts']
            for test in tests if test['alert_rule_test'][0]['alertname'] == webhook_alert
        )
        for initial_count, expected in [(3, expected_webhook), (0, [])]:
            tests.append({
                'interval': '1m',
                'input_series': [
                    {'series': 'portal_payment_webhook_failures_total' + portal,
                     'values': f'{initial_count}x12'},
                    {'series': 'portal_http_requests_total' + webhook,
                     'values': '3+3x12'},
                    {'series': 'portal_process_uptime_seconds' + portal,
                     'values': '30+60x12'},
                ],
                'alert_rule_test': [
                    {'eval_time': at, 'alertname': webhook_alert, 'exp_alerts': alerts}
                    for at, alerts in [('1m', []), ('2m', expected), ('10m', [])]
                ],
            })

        expected_admission = next(
            test['alert_rule_test'][2]['exp_alerts']
            for test in tests
            if test['alert_rule_test'][0]['alertname'] == 'PortalNativeAdmissionRateLimited'
        )
        admission_alert = 'PortalNativeAdmissionRateLimited'
        admission_counter = 'portal_native_admission_refusals_total'
        # Bursts are three minutes apart. The first gap spans the pending period.
        # A lone refusal never pages, even after the pending period could elapse.
        for values, checks in [
            ('0 2x5 4x5 6x15', [
                ('2m', []), ('2m30s', expected_admission), ('3m', expected_admission),
                ('6m', expected_admission), ('11m', expected_admission), ('11m30s', []),
            ]),
            ('0x10 1x12', [('7m30s', []), ('10m', []), ('10m30s', [])]),
        ]:
            tests.append({
                'interval': '30s',
                'input_series': [{'series': admission_counter + portal, 'values': values}],
                'alert_rule_test': [
                    {'eval_time': at, 'alertname': admission_alert, 'exp_alerts': alerts}
                    for at, alerts in checks
                ],
            })

        # The zero samples represent the start timestamps ingested by Prometheus.
        # Each observed webhook process reports the same positive first sample.
        for alert, metric, values, firing, expected in [
            (admission_alert, admission_counter,
             '0 10 10 20 20x5', '2m30s', expected_admission),
            (webhook_alert, 'portal_payment_webhook_failures_total',
             '0 1 0 1 0 1 1x10', '4m30s', expected_webhook),
            (webhook_alert, 'portal_payment_webhook_failures_total',
             '100x21 101 102 102x6', '14m', []),
        ]:
            tests.append({
                'interval': '30s',
                'input_series': [{'series': metric + portal, 'values': values}],
                'alert_rule_test': [{'eval_time': firing, 'alertname': alert, 'exp_alerts': expected}],
            })

        disk_alert = 'PortalDiskTelemetryUnavailable'
        for samples, labels in [
            ([], {'job': 'oracle_disk'}),
            ([('up{job="oracle_disk",instance="oracle"}', '0x7')], {'job': 'oracle_disk', 'instance': 'oracle'}),
            ([('up{job="oracle_disk",instance="oracle"}', '1x7')], {'job': 'oracle_disk', 'instance': 'oracle'}),
        ]:
            expected = {
                'exp_labels': {**labels, 'severity': 'warning', 'service': 'disk'},
                'exp_annotations': {
                    'summary': 'Oracle filesystem telemetry is missing or its private scrape is failing.',
                    'runbook_url': ('https://github.com/Oteryn/Oteryn-Platform/blob/main/'
                                    'docs/operations/INCIDENT_RECOVERY_RUNBOOK.md#read-status-and-isolate'),
                },
            }
            tests.append({
                'interval': '30s',
                'input_series': [{'series': name, 'values': values} for name, values in samples],
                'alert_rule_test': [
                    {'eval_time': at, 'alertname': disk_alert, 'exp_alerts': alerts}
                    for at, alerts in [('1m30s', []), ('2m', [expected])]
                ],
            })

        with TemporaryDirectory() as temporary:
            fixture = Path(temporary) / 'rules.test.yml'
            fixture.write_text(json.dumps({
                'rule_files': [str(HERE / 'alerts.yml')],
                'evaluation_interval': '30s',
                'tests': tests,
            }))
            result = subprocess.run(['promtool', EXTENDED_RANGES, 'test', 'rules', fixture],
                                    capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


class Monitoring(unittest.TestCase):
    def test_discord_receiver_accepts_every_configured_rule(self):
        import yaml

        config = yaml.safe_load((HERE / 'prometheus.yml').read_text())
        rules = {}
        for pattern in config['rule_files']:
            files = sorted(HERE.glob(pattern))
            self.assertTrue(files, pattern)
            for path in files:
                for group in yaml.safe_load(path.read_text())['groups']:
                    for rule in group['rules']:
                        if 'alert' in rule:
                            rules[rule['alert']] = rule

        with server(discord.Receiver) as receiver, \
             patch.object(discord, 'webhook_path', return_value='/api/webhooks/123/synthetic'), \
             patch.object(discord.http.client, 'HTTPSConnection') as connect:
            connect.return_value.getresponse.return_value.status = 204

            def alert(rule_name, status):
                rule = rules[rule_name]
                return {'status': status, 'labels': rule['labels'], 'annotations': rule['annotations']}

            def expect_delivery(alerts, expected):
                connect.reset_mock()
                body = json.dumps({'alerts': alerts}).encode()
                self.assertEqual(request(receiver, '/notify', body=body)[0], 204)
                connect.return_value.request.assert_called_once()
                sent = json.loads(connect.return_value.request.call_args.args[2])
                self.assertEqual(sent['content'].splitlines(), sorted(expected))
                self.assertEqual(sent['allowed_mentions'], {'parse': []})

            def line(alert):
                labels = alert['labels']
                return f"[{alert['status']} / {labels['severity']}] {labels['service']} — {alert['annotations']['summary']}"

            for status in ('firing', 'resolved'):
                for name in rules:
                    with self.subTest(rule=name, status=status):
                        valid = alert(name, status)
                        expect_delivery([valid], [line(valid)])

                valid = [alert(name, status) for name in
                         ('PortalUnavailable', 'PortalDatabaseUnavailable', 'PortalPaymentWebhookFailures')]
                for bad in (None, {'status': status},
                            {**valid[0], 'labels': {'severity': 'critical', 'service': 'unknown'}},
                            {**valid[0], 'annotations': {'summary': 'x' * 161}}):
                    with self.subTest(status=status, invalid_alert=bad):
                        expect_delivery([valid[0], bad, *valid[1:]], [line(item) for item in valid])

    def test_admin_control_agent_lost_fires_and_resolves(self):
        with TemporaryDirectory() as temporary:
            case = Path(temporary) / 'agent-lost.yml'
            case.write_text(f"""rule_files:
  - {HERE / 'alerts.yml'}
evaluation_interval: 10s
tests:
  - interval: 10s
    input_series:
      - series: 'portal_admin_control_agents_lost{{job="portal"}}'
        values: '0 0 0 1 1 0'
    alert_rule_test:
      - eval_time: 20s
        alertname: PortalAdminControlAgentLost
        exp_alerts: []
      - eval_time: 30s
        alertname: PortalAdminControlAgentLost
        exp_alerts:
          - exp_labels:
              job: portal
              severity: warning
              service: admin-control
            exp_annotations:
              summary: A registered Game admin control agent has lost contact.
      - eval_time: 50s
        alertname: PortalAdminControlAgentLost
        exp_alerts: []
""")
            subprocess.run(['promtool', EXTENDED_RANGES, 'test', 'rules', case], check=True, capture_output=True)

    def test_discord_receiver_validates_input_and_redacts_delivery_failures(self):
        alert = {'status': 'firing', 'labels': {'severity': 'critical', 'service': 'worker',
                                              'instance': 'discard-private-host'},
                 'annotations': {'summary': 'Worker stalled.', 'details': 'discard-private-detail'}}
        body = json.dumps({'alerts': [alert, alert]}).encode()
        with TemporaryDirectory() as temporary, server(discord.Receiver) as receiver:
            file = Path(temporary) / 'webhook'
            file.write_text(f'https://discord.com/api/webhooks/123/{WEBHOOK_TOKEN}\n')
            file.chmod(0o600)
            self.assertTrue(discord.webhook_path(file).endswith(WEBHOOK_TOKEN))
            with patch.dict(os.environ, {'OTERYN_DISCORD_WEBHOOK_FILE': str(file)}), \
                 patch.object(discord.http.client, 'HTTPSConnection') as connect, \
                 redirect_stderr(StringIO()) as logs:
                connect.return_value.getresponse.return_value.status = 204
                self.assertEqual(request(receiver, '/notify', body=body)[0], 204)
                method, path, sent, headers = connect.return_value.request.call_args.args
                self.assertEqual((method, path, headers['Content-Type']),
                                 ('POST', f'/api/webhooks/123/{WEBHOOK_TOKEN}', 'application/json'))
                self.assertEqual(json.loads(sent), {
                    'content': '[firing / critical] worker — Worker stalled.',
                    'allowed_mentions': {'parse': []},
                })
                for bad in (b'{}', b'{"alerts":[]}', b'{"alerts":[null]}', b'{"alerts":{}}',
                            b'x' * (discord.MAX_BODY + 1)):
                    self.assertEqual(request(receiver, '/notify', body=bad)[0], 400)
                self.assertEqual(request(receiver, '/elsewhere', body=body)[0], 404)
                self.assertEqual(connect.call_count, 1)
                for code in (302, 429, 500):
                    connect.return_value.getresponse.return_value.status = code
                    self.assertEqual(request(receiver, '/notify', body=body)[0], 503)
                    self.assertIn(f'Discord alert delivery failed (HTTP {code})', logs.getvalue())
                connect.return_value.request.side_effect = OSError(WEBHOOK_TOKEN)
                self.assertEqual(request(receiver, '/notify', body=body)[0], 503)
                file.chmod(0o644)
                self.assertEqual(request(receiver, '/notify', body=body)[0], 503)
                file.chmod(0o600)
                file.write_text(f'http://example.invalid/{WEBHOOK_TOKEN}')
                self.assertEqual(request(receiver, '/notify', body=body)[0], 503)
                self.assertIn('Discord alert delivery failed (configuration or transport)', logs.getvalue())
                self.assertNotIn(WEBHOOK_TOKEN, logs.getvalue())

    def test_live_alert_pipeline_fires_recovers_and_pages_when_the_origin_is_gone(self):
        with TemporaryDirectory() as temporary, ExitStack() as stack:
            root = Path(temporary)
            origin = stack.enter_context(server(PortalFixture))
            origin.worker_status = 200
            origin.database_signal = 1
            public, private = free_address(), free_address()
            # Host names are placeholders with production defaults.
            edge = re.sub(r'\{\$[A-Z_]+:([^{}]+)\}', r'\1', (HERE.parent / 'Caddyfile').read_text())
            snippets = edge[edge.index('(no_robots) {'):edge.index('\noteryn.com {')]
            apex = edge[edge.index('\noteryn.com {'):edge.index('\nwww.oteryn.com {')]
            probe = edge[edge.index('\nhttp://:9080 {'):edge.index('\n# Native gameplay reaches')]
            edge_config = ('{\n    admin off\n    order abort first\n}\n' + snippets + apex + probe
                           ).replace('172.18.0.20', '127.0.0.1').replace(
                               '\noteryn.com {', f'\nhttp://{public} {{').replace(
                               'http://:9080', f'http://{private}').replace(
                               'platform:8080', f'127.0.0.1:{origin.server_port}').replace(
                               'root /config', f'root {root}')
            (root / 'Caddyfile').write_text(edge_config)
            edge_process = stack.enter_context(daemon(
                root, 'caddy', 'run', '--config', root / 'Caddyfile', '--adapter', 'caddyfile'))
            with patch('urllib.request.getproxies', return_value={}):
                def edge_get(address, path, token=None):
                    headers = {'Authorization': f'Bearer {token}'} if token else {}
                    req = urllib.request.Request(f'http://{address}{path}', headers=headers)
                    try:
                        with urllib.request.urlopen(req, timeout=2) as response:
                            return response.status
                    except urllib.error.HTTPError as error:
                        return error.code
                eventually(lambda: edge_get(public, '/healthz') == 200)
                self.assertEqual(edge_get(public, '/metrics', METRICS_TOKEN), 404)
                self.assertEqual(edge_get(public, '/release/worker'), 404)
                self.assertEqual(edge_get(private, '/metrics'), 404)
                self.assertEqual(edge_get(private, '/metrics', 'wrong'), 404)
                self.assertEqual(edge_get(private, '/metrics', METRICS_TOKEN), 200)
                self.assertEqual(edge_get(private, '/release/worker'), 200)
                self.assertEqual(edge_get(private, '/healthz'), 404)
                marker = root / 'portal-maintenance'
                marker.touch()
                self.assertEqual(edge_get(public, '/healthz'), 503)
                self.assertEqual(edge_get(private, '/metrics', METRICS_TOKEN), 200)
                self.assertEqual(edge_get(private, '/release/worker'), 200)
                marker.unlink()
            smtp = stack.enter_context(server(SmtpFixture, socketserver.ThreadingTCPServer))
            certificate, key = root / 'cert.pem', root / 'key.pem'
            subprocess.run(['openssl', 'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
                            '-subj', '/CN=127.0.0.1', '-addext', 'subjectAltName=IP:127.0.0.1',
                            '-out', certificate, '-keyout', key], check=True, capture_output=True)
            smtp.tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            smtp.tls.load_cert_chain(certificate, key)
            target_dir = root / 'targets'
            target_dir.mkdir()
            smtp_targets = target_dir / 'smtp.json'
            smtp_targets.write_text(json.dumps([{'targets': [f'127.0.0.1:{smtp.server_address[1]}'],
                                                 'labels': {'module': 'smtp_starttls'}}]))
            sink = stack.enter_context(server(discord.Receiver))
            sent = []
            stack.enter_context(patch.object(discord, 'deliver', side_effect=lambda body: sent.append(json.loads(body)) or 204))

            prometheus_address, alertmanager_address, blackbox_address = [free_address() for _ in range(3)]
            metrics_file = root / 'metrics-token'
            metrics_file.write_text(METRICS_TOKEN)
            prometheus_config = (HERE / 'prometheus.yml').read_text().replace(
                '127.0.0.1:19093', alertmanager_address).replace('127.0.0.1:19115', blackbox_address).replace(
                '127.0.0.1:19080', private).replace(
                'https://oteryn.com/healthz', f'http://{public}/healthz').replace(
                'https://oteryn.com/static/css/tokens.css', f'http://{public}/static/css/tokens.css').replace(
                '/run/monitoring/metrics-token', str(metrics_file)).replace(
                '/run/monitoring/targets', str(target_dir)).replace('30s', '1s').replace('8s', '900ms')
            prometheus_config = prometheus_config.replace('      - files: [', '      - refresh_interval: 1s\n        files: [')
            alert_config = (HERE / 'alertmanager.yml').read_text().replace(
                'http://127.0.0.1:19094/notify', url(sink, '/notify')).replace('30s', '100ms').replace('5m', '1s')
            rules = (HERE / 'alerts.yml').read_text().replace('for: 2m', 'for: 1s').replace('for: 5m', 'for: 1s')
            blackbox_config = (HERE / 'blackbox.yml').read_text().replace(
                '  smtp_starttls:\n    prober: tcp\n    timeout: 5s\n    tcp:\n',
                f'  smtp_starttls:\n    prober: tcp\n    timeout: 5s\n    tcp:\n      tls_config:\n        ca_file: {certificate}\n')
            for name, config in [('prometheus', prometheus_config), ('alertmanager', alert_config),
                                 ('alerts', rules), ('blackbox', blackbox_config)]:
                (root / (name + '.yml')).write_text(config)
            subprocess.run(['promtool', EXTENDED_RANGES, 'check', 'config', root / 'prometheus.yml'], check=True)
            subprocess.run(['amtool', 'check-config', root / 'alertmanager.yml'], check=True)
            stack.enter_context(daemon(root, 'blackbox_exporter', f'--config.file={root}/blackbox.yml',
                                       f'--web.listen-address={blackbox_address}'))
            stack.enter_context(daemon(root, 'alertmanager', f'--config.file={root}/alertmanager.yml',
                                       f'--web.listen-address={alertmanager_address}', '--cluster.listen-address=',
                                       f'--storage.path={root}/alertmanager'))
            stack.enter_context(daemon(root, 'prometheus', EXTENDED_RANGES, f'--config.file={root}/prometheus.yml',
                                       f'--web.listen-address={prometheus_address}',
                                       f'--storage.tsdb.path={root}/prometheus'))

            def metric(expression):
                query = urllib.parse.urlencode({'query': expression})
                with urllib.request.urlopen(f'http://{prometheus_address}/api/v1/query?{query}', timeout=2) as response:
                    return json.load(response)['data']['result']

            def contents():
                return '\n'.join(message['content'] for message in sent)

            eventually(lambda: len(metric('probe_success == 1')) == 4
                       and metric('portal_metrics_db_up == 1'))
            origin.database_signal = None
            eventually(lambda: '[firing / critical] database' in contents())
            origin.database_signal = 1
            eventually(lambda: '[resolved / critical] database' in contents())

            origin.worker_status = 503
            eventually(lambda: '[firing / critical] worker' in contents())
            # Cross three evaluation/dispatch intervals without a new notification
            # for the same firing group.
            fired = contents().count('[firing / critical] worker')
            eventually(lambda: metric('changes(scrape_duration_seconds{job="probe_http",service="worker"}[4s]) >= 3'))
            self.assertEqual(contents().count('[firing / critical] worker'), fired)
            origin.worker_status = 200
            eventually(lambda: '[resolved / critical] worker' in contents())

            smtp_targets.write_text('[]')
            eventually(lambda: '[firing / warning] smtp' in contents())
            origin.shutdown()
            origin.server_close()
            edge_process.terminate()
            eventually(lambda: '[firing / critical] portal — Public portal' in contents()
                       and '[firing / critical] portal — The private portal metrics scrape' in contents())
            self.assertNotIn(METRICS_TOKEN, contents())
            self.assertTrue(all(message['allowed_mentions'] == {'parse': []} for message in sent))


class AlertRuleTest(unittest.TestCase):
    def test_admin_control_agent_lost_falls_back_for_unreported_agents(self):
        with TemporaryDirectory() as directory:
            case = Path(directory) / 'agent-lost-mixed.yml'
            case.write_text(f"""\
rule_files:
  - {HERE / 'alerts.yml'}
evaluation_interval: 10s
tests:
  - interval: 10s
    input_series:
      - series: 'portal_admin_agent_contact_age_seconds{{job="portal",instance="staff",agent_id="fresh"}}'
        values: '30+0x3'
      - series: 'portal_admin_agent_contact_age_seconds{{job="portal",instance="staff",agent_id="stale"}}'
        values: '40 50 60 70'
      - series: 'portal_admin_agent_lost_after_seconds{{job="portal",instance="staff"}}'
        values: '40+0x3'
      - series: 'portal_admin_control_agents_lost{{job="portal",instance="staff"}}'
        values: '1 2 2 1'
      - series: 'portal_admin_control_agents_lost_unreported{{job="portal",instance="staff"}}'
        values: '0 0 1 0'
    alert_rule_test:
      - eval_time: 0s
        alertname: PortalAdminControlAgentLost
        exp_alerts: []
      - eval_time: 10s
        alertname: PortalAdminControlAgentLost
        exp_alerts: []
      - eval_time: 20s
        alertname: PortalAdminControlAgentLost
        exp_alerts:
          - exp_labels:
              job: portal
              instance: staff
              severity: warning
              service: admin-control
            exp_annotations:
              summary: A registered Game admin control agent has lost contact.
      - eval_time: 20s
        alertname: PortalAdminAgentLost
        exp_alerts:
          - exp_labels:
              job: portal
              instance: staff
              agent_id: stale
              severity: warning
              service: portal
            exp_annotations:
              summary: Game admin agent stale has lost contact or reported an invalid contact time.
      - eval_time: 30s
        alertname: PortalAdminControlAgentLost
        exp_alerts: []
""")
            subprocess.run(['promtool', EXTENDED_RANGES, 'test', 'rules', case], check=True)

    def test_admin_agent_lost_fires_at_configured_threshold_and_resolves_on_contact(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            shutil.copyfile(HERE / 'alerts.yml', root / 'alerts.yml')
            case = root / 'agent-lost.yml'
            case.write_text("""\
rule_files: [alerts.yml]
evaluation_interval: 10s
tests:
  - interval: 10s
    input_series:
      - series: 'portal_admin_agent_contact_age_seconds{job="portal",instance="staff",agent_id="world-a"}'
        values: '0 10 20 30 40 0 -1 0'
      - series: 'portal_admin_agent_lost_after_seconds{job="portal",instance="staff"}'
        values: '40+0x7'
      - series: 'portal_admin_control_agents_lost{job="portal",instance="staff"}'
        values: '0 0 0 1 1 0 1 0'
    alert_rule_test:
      - eval_time: 30s
        alertname: PortalAdminControlAgentLost
        exp_alerts: []
      - eval_time: 40s
        alertname: PortalAdminControlAgentLost
        exp_alerts: []
      - eval_time: 60s
        alertname: PortalAdminAgentLost
        exp_alerts:
          - exp_labels:
              job: portal
              instance: staff
              agent_id: world-a
              severity: warning
              service: portal
            exp_annotations:
              summary: Game admin agent world-a has lost contact or reported an invalid contact time.
      - eval_time: 70s
        alertname: PortalAdminAgentLost
        exp_alerts: []
      - eval_time: 30s
        alertname: PortalAdminAgentLost
        exp_alerts: []
      - eval_time: 40s
        alertname: PortalAdminAgentLost
        exp_alerts:
          - exp_labels:
              job: portal
              instance: staff
              agent_id: world-a
              severity: warning
              service: portal
            exp_annotations:
              summary: Game admin agent world-a has lost contact or reported an invalid contact time.
      - eval_time: 50s
        alertname: PortalAdminAgentLost
        exp_alerts: []
""")
            subprocess.run(['promtool', EXTENDED_RANGES, 'test', 'rules', case], cwd=root, check=True)


if __name__ == '__main__':
    missing = [tool for tool in ('prometheus', 'promtool', 'alertmanager', 'amtool', 'blackbox_exporter', 'caddy', 'openssl')
               if shutil.which(tool) is None]
    if missing:
        raise SystemExit('Required monitoring qualification tools: ' + ', '.join(missing))
    unittest.main()
