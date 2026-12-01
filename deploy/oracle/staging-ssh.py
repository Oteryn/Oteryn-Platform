#!/usr/bin/python3
"""Forced SSH command for the Oracle staging runner key.

Installed root-owned next to staging-deploy.py and referenced from one
``restrict,command=`` line in root's authorized_keys. The key holder may only
read staging status/logs or queue a deploy of an exact SHA; the staging CLI
validates the SHA, the branch eligibility and the spec filter again.
"""
import json
import os
import re
import subprocess
import sys

CLI = '/opt/oteryn-staging/staging-deploy.py'
SHA_RE = re.compile(r'[0-9a-f]{40}')
ATTEMPT_RE = re.compile(r'[0-9a-f]{32}')
PROTOCOL = 'staging-attempt-v1'
SPEC_RE = re.compile(r'specs/[A-Za-z0-9_-][A-Za-z0-9._/-]{0,199}\.spec\.mjs')
CRATES_RE = re.compile(r'[a-z0-9_-]{1,64}(,[a-z0-9_-]{1,64}){0,19}')
PENDING = 2


class Refusal(ValueError):
    pass


def parse(command):
    words = command.split()
    if words == ['protocol']:
        return words
    if words and words[0] in ('status', 'logs', 'report'):
        if (len(words) == 3 and SHA_RE.fullmatch(words[1])
                and ATTEMPT_RE.fullmatch(words[2])):
            return words
        if words[0] != 'report' and (
                len(words) == 1 or (len(words) == 2 and SHA_RE.fullmatch(words[1]))):
            return words
        raise Refusal('expected status or logs [sha [attempt]], or report <sha> <attempt>')
    if not words or words[0] != 'deploy' or len(words) not in (2, 3, 4, 5):
        raise Refusal('allowed: protocol | status | logs | report | deploy <sha> '
                      '[--deploy-only | --full-suite | specs/<file>.spec.mjs] [--pg-tests a,b]')
    argv, rest = ['deploy'], words[1:]
    sha = rest.pop(0)
    if not SHA_RE.fullmatch(sha):
        raise Refusal('deploy requires a full lowercase SHA')
    argv.append(sha)
    if rest and rest[0] != '--pg-tests':
        spec = rest.pop(0)
        if spec not in ('--deploy-only', '--full-suite') and (
                '..' in spec.split('/') or not SPEC_RE.fullmatch(spec)):
            raise Refusal('spec must be a specs/<file>.spec.mjs path')
        argv.append(spec)
    if rest:
        if '--deploy-only' in argv:
            raise Refusal('--pg-tests requires qualification')
        if len(rest) != 2 or rest[0] != '--pg-tests' or not CRATES_RE.fullmatch(rest[1]):
            raise Refusal('--pg-tests requires comma-separated crate names')
        argv += rest
    return argv


def cli(argv, capture=False):
    environment = os.environ.copy()
    environment.pop('SSH_ORIGINAL_COMMAND', None)
    return subprocess.run([sys.executable, CLI, *argv], stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE if capture else None, text=True, check=False,
                          env=environment)


def verify_protocol():
    result = cli(['protocol'], capture=True)
    if result.returncode != 0 or result.stdout.strip() != PROTOCOL:
        print(f'refused: install the reviewed {PROTOCOL} host helpers', file=sys.stderr)
        return False
    return True


def pending_other(sha):
    result = cli(['status'], capture=True)
    if result.returncode != PENDING:
        return None
    for line in result.stdout.splitlines():
        try:
            record = json.loads(line)
        except ValueError:
            continue
        if isinstance(record, dict) and 'phase' in record and record.get('sha') != sha:
            return record.get('sha') or 'unknown'
    return None


def main(environ=os.environ):
    try:
        argv = parse(environ.get('SSH_ORIGINAL_COMMAND', ''))
    except Refusal as error:
        print(f'refused: {error}', file=sys.stderr)
        return 64
    if not verify_protocol():
        return 78
    if argv == ['protocol']:
        print(PROTOCOL)
        return 0
    if argv[0] == 'deploy':
        other = pending_other(argv[1])
        if other:
            print(f'refused: deploy of {other} is still pending', file=sys.stderr)
            return 75
        argv[0] = 'runner-deploy'
    elif len(argv) == 2:
        # Compatibility for the workflow's SHA-only calls. Operator deploys
        # cannot repoint the runner's receipt. Its final logs are a live report.
        argv[0] = 'runner-status' if argv[0] == 'status' else 'runner-report'
    return cli(argv).returncode


if __name__ == '__main__':
    sys.exit(main())
