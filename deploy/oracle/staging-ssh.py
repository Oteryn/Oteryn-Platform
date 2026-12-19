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
import time

CLI = '/opt/oteryn-staging/staging-deploy.py'
SHA_RE = re.compile(r'[0-9a-f]{40}')
RECEIPT_RE = re.compile(r'([0-9a-f]{40})\.([0-9a-f]{32})')
SPEC_RE = re.compile(r'specs/[A-Za-z0-9_-][A-Za-z0-9._/-]{0,199}\.spec\.mjs')
CRATES_RE = re.compile(r'[a-z0-9_-]{1,64}(,[a-z0-9_-]{1,64}){0,19}')
PENDING = 2


class Refusal(ValueError):
    pass


def parse(command):
    words = command.split()
    if words and words[0] in ('status', 'logs'):
        if len(words) == 1 or (len(words) == 2 and (
                SHA_RE.fullmatch(words[1]) or RECEIPT_RE.fullmatch(words[1]))):
            return words
        raise Refusal('status and logs accept only a full lowercase SHA or attempt receipt')
    if not words or words[0] != 'deploy' or len(words) not in (2, 3, 4, 5):
        raise Refusal('allowed: status [sha[.attempt]] | logs [sha[.attempt]] | deploy <sha> '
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
    return subprocess.run([sys.executable, CLI, *argv], stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE if capture else None, text=True, check=False,
                          env=os.environ | {'OTERYN_STAGING_SSH': '1'})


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


def wait_for_receipt(match, mode):
    sha, attempt = match.groups()
    deadline = time.monotonic() + 4 * 3600
    while True:
        result = cli(['logs', match[0]], capture=True)
        try:
            status = json.loads(result.stdout.partition('\n')[0])
        except ValueError:
            status = None
        if (not isinstance(status, dict) or
                (status.get('sha'), status.get('attempt'), status.get('mode')) != (sha, attempt, mode) or
                result.returncode != {'passed': 0, 'failed': 1}.get(status.get('phase'), PENDING)):
            print('Staging attempt receipt unavailable or mismatched', file=sys.stderr)
            return 1
        if result.returncode != PENDING:
            # Only the validated receipt fields; the full log is read later with `logs`.
            print(f"Staging attempt {match[0]} {mode} {status['phase']}")
            return result.returncode
        if time.monotonic() >= deadline:
            print('Staging attempt did not finish in time', file=sys.stderr)
            return 1
        time.sleep(5)


def deploy(argv):
    result = cli(argv, capture=True)
    print(result.stdout, end='', flush=True)
    if result.returncode != 0:
        return result.returncode
    prefix = 'Staging deployment queued for '
    line = result.stdout.strip()
    if line == prefix + argv[1]:
        # The predecessor helper only returns the queued SHA.
        return 0
    match = RECEIPT_RE.fullmatch(line.removeprefix(prefix)) if line.startswith(prefix) else None
    if not match or match[1] != argv[1]:
        print('Invalid staging attempt receipt', file=sys.stderr)
        return 1
    mode = 'deploy-only' if '--deploy-only' in argv else 'qualification'
    return wait_for_receipt(match, mode)


def main(environ=os.environ):
    try:
        argv = parse(environ.get('SSH_ORIGINAL_COMMAND', ''))
    except Refusal as error:
        print(f'refused: {error}', file=sys.stderr)
        return 64
    if argv[0] == 'deploy':
        other = pending_other(argv[1])
        if other:
            print(f'refused: deploy of {other} is still pending', file=sys.stderr)
            return 75
        return deploy(argv)
    return cli(argv).returncode


if __name__ == '__main__':
    sys.exit(main())
