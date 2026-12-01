import importlib.util
import re
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import subprocess
from threading import Event, Thread
import time
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('actions_deploy', Path(__file__).with_name('actions-deploy.py'))
deploy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(deploy)


class ReleaseReadiness(unittest.TestCase):
    def test_http_probes_cover_the_image_asset_contract(self):
        main = Path(__file__).resolve().parents[2] / 'portal-rs/bin/oteryn-portal/src/main.rs'
        manifest = main.read_text().split('const REQUIRED_STATIC_ASSETS:', 1)[1].split('];', 1)[0]
        self.assertEqual(tuple('/static/' + path for path in re.findall(r'"([^"]+)"', manifest)),
                         deploy.STATIC_PATHS)

    def test_release_probes_require_all_roles(self):
        calls = []
        infos = {
            'portal': {'NetworkSettings': {'Networks': {deploy.PORTAL_NETWORK: {'IPAddress': '172.18.0.42'}}}},
            'portal-worker': {'State': {'StartedAt': '2026-11-29T00:00:00Z'}},
        }
        with patch.object(deploy, 'run', side_effect=lambda args, **kw: calls.append(args) or '200'):
            deploy.release_probes(infos, time.monotonic() + 10)
        self.assertIn(['docker', 'exec', deploy.PORTAL_CONTAINERS['portal'], '/app/oteryn-portal', 'check-readiness', 'serve', '--require-signup'], calls)
        self.assertIn(['docker', 'exec', deploy.PORTAL_CONTAINERS['portal-worker'], '/app/oteryn-portal', 'check-readiness', 'worker', '2026-11-29T00:00:00Z'], calls)
        self.assertIn(['docker', 'exec', deploy.PORTAL_CONTAINERS['portal-gateway'], '/app/oteryn-portal', 'check-readiness', 'gateway'], calls)
        self.assertEqual([args[-1] for args in calls if args[0] == 'curl'], [
            'http://172.18.0.42:8080/readyz', 'http://172.18.0.42:8080/en/register',
            'http://172.18.0.42:8080/pl/register',
            *('http://172.18.0.42:8080' + path for path in deploy.STATIC_PATHS),
            'http://172.18.0.42:8081/health',
        ])
        for address in ('', '127.0.0.1:666', 'not-an-ip'):
            with self.subTest(address=address):
                infos['portal']['NetworkSettings']['Networks'][deploy.PORTAL_NETWORK]['IPAddress'] = address
                with patch.object(deploy, 'run') as run, self.assertRaisesRegex(ValueError, 'address'):
                    deploy.release_probes(infos, time.monotonic() + 10)
                run.assert_not_called()


    def test_release_probes_refuse_failures_and_timeouts_per_role(self):
        for role in deploy.PORTAL_APPS:
            for error in (subprocess.CalledProcessError(1, []), subprocess.TimeoutExpired([], 1)):
                with self.subTest(role=role, error=type(error)):
                    with patch.object(deploy, 'run', side_effect=error):
                        with self.assertRaisesRegex(ValueError, role):
                            deploy.role_ready(role, time.monotonic() + 2, *(['2026-11-29T00:00:00Z'] if role == 'portal-worker' else []))

    def test_http_probe_rejects_failure_redirect_and_stalled_server(self):
        resume = Event()

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                if self.path == '/stall':
                    resume.wait(3)
                    return
                self.send_response({'/health': 200, '/redirect': 302}.get(self.path, 503))
                if self.path == '/redirect':
                    self.send_header('Location', '/health')
                self.end_headers()

            def log_message(self, *args):
                pass

        with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
            thread = Thread(target=server.serve_forever)
            thread.start()
            try:
                deadline = time.monotonic() + 5
                deploy.http_ready('127.0.0.1', server.server_port, '/health', deadline)
                for path in ('/readyz', '/en/register', '/pl/register', '/redirect'):
                    with self.subTest(path=path), self.assertRaisesRegex(ValueError, path):
                        deploy.http_ready('127.0.0.1', server.server_port, path, deadline)
                started = time.monotonic()
                with self.assertRaisesRegex(ValueError, '/stall'):
                    deploy.http_ready('127.0.0.1', server.server_port, '/stall', started + 0.2)
                self.assertLess(time.monotonic() - started, 1)
            finally:
                resume.set()
                server.shutdown()
                thread.join()

    def test_expired_budget_starts_no_command(self):
        with patch.object(deploy, 'run') as run, self.assertRaisesRegex(ValueError, 'deadline'):
            deploy.role_ready('portal', time.monotonic() - 1)
        run.assert_not_called()
