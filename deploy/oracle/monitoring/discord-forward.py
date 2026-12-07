#!/usr/bin/env python3
"""Alertmanager's loopback receiver. Forward only the fields needed to page."""
import http.client
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
import re
import stat
import sys

MAX_BODY = 65536
MAX_MESSAGE = 2000
DISCORD_HOST = 'discord.com'
WEBHOOK_URL = re.compile(r'https://discord\.com(/api/webhooks/[0-9]+/[A-Za-z0-9_-]+)')
DEFAULT_FILE = '/etc/oteryn/alerts/discord-webhook-url'
SERVICES = ('portal', 'database', 'worker', 'smtp', 'admin-control', 'character-commands',
            'native-admission', 'disk', 'payments', 'content', 'cdn')


def webhook_path(file):
    fd = os.open(file, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, encoding='ascii') as stream:
        info = os.fstat(stream.fileno())
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid()
                or stat.S_IMODE(info.st_mode) not in (0o400, 0o600)):
            raise ValueError('invalid Discord webhook file permissions')
        raw = stream.read(1025)
    match = WEBHOOK_URL.fullmatch(raw.removesuffix('\n'))
    if len(raw) > 1024 or match is None:
        raise ValueError('invalid Discord webhook configuration')
    return match[1]


def message(payload):
    alerts = payload['alerts']
    if not isinstance(alerts, list):
        raise ValueError('invalid alert group')
    lines = set()
    for alert in alerts:
        try:
            status = alert['status']
            severity = alert['labels']['severity']
            service = alert['labels']['service']
            summary = alert['annotations']['summary']
        except (KeyError, TypeError):
            continue
        if (status not in ('firing', 'resolved') or severity not in ('critical', 'warning')
                or service not in SERVICES
                or not isinstance(summary, str) or not summary.isprintable() or not 0 < len(summary) <= 160):
            continue
        lines.add(f'[{status} / {severity}] {service} — {summary}')
    content = '\n'.join(sorted(lines))
    if not 0 < len(content) <= MAX_MESSAGE:
        raise ValueError('invalid message length')
    return json.dumps({'content': content, 'allowed_mentions': {'parse': []}})


def deliver(body):
    # Keep response bodies and exceptions out of logs. They may contain the
    # secret path, e.g. in a proxy's error page. Redirects are never followed.
    path = webhook_path(os.environ.get('OTERYN_DISCORD_WEBHOOK_FILE', DEFAULT_FILE))
    connection = http.client.HTTPSConnection(DISCORD_HOST, timeout=5)
    try:
        connection.request('POST', path, body, {'Content-Type': 'application/json'})
        return connection.getresponse().status
    finally:
        connection.close()


class Receiver(BaseHTTPRequestHandler):
    def setup(self):
        super().setup()
        self.connection.settimeout(5)

    def do_POST(self):
        if self.path != '/notify':
            self.send_error(404)
            return
        try:
            lengths = self.headers.get_all('Content-Length') or []
            if len(lengths) != 1 or self.headers.get('Transfer-Encoding'):
                raise ValueError('invalid framing')
            length = int(lengths[0])
            if not 0 < length <= MAX_BODY:
                raise ValueError('invalid length')
            body = message(json.loads(self.rfile.read(length)))
        except (AttributeError, KeyError, TypeError, ValueError, OSError, RecursionError):
            self.send_error(400)
            return

        try:
            status = deliver(body)
        except (OSError, ValueError, http.client.HTTPException):
            print('Discord alert delivery failed (configuration or transport)', file=sys.stderr, flush=True)
            self.send_error(503)
            return
        if not 200 <= status < 300:
            print(f'Discord alert delivery failed (HTTP {status})', file=sys.stderr, flush=True)
            self.send_error(503)
            return
        self.send_response(204)
        self.end_headers()

    def log_message(self, *args):
        pass


if __name__ == '__main__':
    with HTTPServer(('127.0.0.1', 19094), Receiver) as server:
        server.serve_forever()
