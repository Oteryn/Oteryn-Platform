"""edge-certificates.py fails on short-lived, untrusted or wrong-name certificates."""
import datetime
import importlib.util
import io
import os
from pathlib import Path
import socket
import ssl
import subprocess
import tempfile
import threading
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location('edge_certificates', HERE / 'edge-certificates.py')
edge = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(edge)
NAME = 'edge.test.invalid'


class TlsServer:
    """One-shot local TLS server presenting a self-signed certificate for NAME."""

    def __init__(self, directory, days):
        self.cert = Path(directory) / f'{days}.pem'
        key = Path(directory) / f'{days}.key'
        subprocess.run(['openssl', 'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', str(days),
                        '-subj', '/CN=' + NAME, '-addext', 'subjectAltName=DNS:' + NAME,
                        '-keyout', str(key), '-out', str(self.cert)], check=True, capture_output=True)
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(self.cert, key)
        self.listener = socket.create_server(('127.0.0.1', 0))
        self.port = self.listener.getsockname()[1]
        threading.Thread(target=self.serve, args=(context,), daemon=True).start()

    def serve(self, context):
        with self.listener:
            conn, _ = self.listener.accept()
        try:
            with context.wrap_socket(conn, server_side=True) as tls:
                tls.recv(1)
        except (OSError, ssl.SSLError):
            pass

    def trusting(self):
        return edge.tls_context(str(self.cert))


class EdgeCertificates(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.now = datetime.datetime.now(datetime.timezone.utc)

    def tearDown(self):
        self.tmp.cleanup()

    def run_check(self, days, host=NAME, trusted=True):
        server = TlsServer(self.tmp.name, days)
        context = server.trusting() if trusted else edge.tls_context()
        return edge.check(host, '127.0.0.1', context, self.now, port=server.port, timeout=5)

    def test_valid_certificate_with_enough_time_passes(self):
        ok, line = self.run_check(60)
        self.assertTrue(ok, line)
        self.assertIn('ok 6', line)

    def test_certificate_expiring_inside_the_threshold_fails(self):
        ok, line = self.run_check(edge.MIN_DAYS - 1)
        self.assertFalse(ok, line)
        self.assertIn('FAIL', line)

    def test_untrusted_certificate_fails(self):
        ok, line = self.run_check(60, trusted=False)
        self.assertFalse(ok, line)
        self.assertIn('SSLCertVerificationError', line)

    def test_certificate_for_another_name_fails(self):
        ok, line = self.run_check(60, host='other.test.invalid')
        self.assertFalse(ok, line)

    def test_context_requires_tls_1_3(self):
        self.assertEqual(edge.tls_context().minimum_version, ssl.TLSVersion.TLSv1_3)

    def test_every_public_edge_host_is_checked(self):
        self.assertEqual(set(edge.HOSTS), {'oteryn.com', 'www.oteryn.com', 'api.oteryn.com',
                                           'login.oteryn.com', 'gateway.oteryn.com', 'game.oteryn.com'})

    def checked(self, argv=(), **environment):
        inherited = {key: value for key, value in os.environ.items() if key not in edge.SETTINGS}
        with patch.dict(os.environ, inherited | environment, clear=True), \
                patch.object(edge, 'check', return_value=(True, '')) as check, \
                patch('sys.stdout', new=io.StringIO()), patch('sys.stderr', new=io.StringIO()):
            self.assertEqual(edge.main(list(argv)), 0)
        return {call.args[1] for call in check.call_args_list}, [call.args[0] for call in check.call_args_list]

    def test_names_and_origin_default_to_production_and_change_only_together(self):
        self.assertEqual(self.checked(), ({edge.ORIGIN}, list(edge.HOSTS)))
        settings = dict(zip(edge.SETTINGS, ('192.0.2.1', 'test-login.oteryn.com', 'test-gateway.oteryn.com',
                                           'test-game.oteryn.com')))
        # The portal and API names have no certificate on a test host's edge.
        self.assertEqual(self.checked(**settings, OTERYN_EDGE_PORTAL_HOST='test.oteryn.com'), (
            {'192.0.2.1'}, ['test-login.oteryn.com', 'test-gateway.oteryn.com', 'test-game.oteryn.com']))
        self.assertEqual(self.checked(['--origin', '192.0.2.2', 'test-game.oteryn.com']),
                         ({'192.0.2.2'}, ['test-game.oteryn.com']))
        for key in settings:
            partial = {name: value for name, value in settings.items() if name != key}
            for changes in (partial, settings | {key: ''}, settings | {key: 'not a name'}):
                with self.subTest(key=key, changes=changes), self.assertRaises(SystemExit) as refused:
                    self.checked(**changes)
                self.assertEqual(refused.exception.code, 2)
        for argv in (['--origin', ''], ['--origin', 'example.invalid'], ['']):
            with self.subTest(argv=argv), self.assertRaises(SystemExit):
                self.checked(argv)


if __name__ == '__main__':
    unittest.main()
