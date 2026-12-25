#!/usr/bin/env python3
"""Create the character-services files of a test host, each only when absent.

Run as root on the new test host. It prints paths, never values, and changes
nothing that already exists. An existing path with another type, owner or mode is
refused, and so is the production host. The Game database
has its own script, prepare-game-db.py.
"""
import argparse
import hashlib
import os
from pathlib import Path
import re
import secrets
import stat
import subprocess
import sys
import tempfile

ROOT = Path('/opt/oteryn-staging')
# Only the production host has this directory (actions-deploy.py creates it).
PRODUCTION_STATE = Path('/opt/oteryn-oracle/state/actions')
ROOT_UID = 0
PORTAL_UID = 10001
CA_DAYS = 3650
LEAF_DAYS = 825
# The portal's rule for a certificate identity, in the stricter lower-case form
# that PORTAL_CHARACTER_COMMAND_IDENTITIES needs. The name is also the certificate's
# common name, which X.509 limits to 64 characters.
NAME_RE = re.compile(r'[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)*')


class Refusal(ValueError):
    pass


def name(value):
    if len(value) > 64 or not NAME_RE.fullmatch(value):
        raise argparse.ArgumentTypeError('must be a lower-case DNS name of at most 64 characters')
    return value


def openssl(*args):
    # Its output can describe keys, so none of it is shown.
    subprocess.run(['openssl', *map(str, args)], check=True, stdin=subprocess.DEVNULL,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def sync_directory(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def metadata(path):
    return path.lstat()


def check_kept(path, is_kind, kind, mode, uid):
    info = metadata(path)
    if not is_kind(info.st_mode) or info.st_uid != uid or stat.S_IMODE(info.st_mode) != mode:
        raise Refusal(f'{path} must be a {kind} with owner {uid} and mode {mode:04o}')


def directory(path, mode, uid):
    """Creates a directory, or checks that an existing one is as this script creates it."""
    if not os.path.lexists(path):
        path.mkdir(mode=0o700)
        if uid != ROOT_UID:
            os.chown(path, uid, uid)
        path.chmod(mode)
        sync_directory(path.parent)
        print(f'created {path}')
        return
    check_kept(path, stat.S_ISDIR, 'directory', mode, uid)


def create(work, files, make):
    """Publishes the files that make() writes to `work`, all of them or none.
    files maps each target path to (mode, owner)."""
    present = [path for path in files if os.path.lexists(path)]
    for path in present:
        check_kept(path, stat.S_ISREG, 'regular file', *files[path])
    if len(present) == len(files):
        for path in files:
            print(f'kept    {path}')
        return
    if present:
        missing = next(path for path in files if path not in present)
        raise Refusal(f'{present[0]} exists without {missing}; remove it to create both again')
    make()
    for path, (mode, uid) in files.items():
        staged = work / path.name
        if uid != ROOT_UID:
            os.chown(staged, uid, uid)
        staged.chmod(mode)
        with staged.open('rb') as stream:
            os.fsync(stream.fileno())
        os.link(staged, path)
        staged.unlink()
        sync_directory(path.parent)
        print(f'created {path}')


def write(path, content):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'wb') as stream:
        stream.write(content)


def private_key(path):
    openssl('genpkey', '-algorithm', 'EC', '-pkeyopt', 'ec_paramgen_curve:P-256', '-out', path)


def issue_ca(work):
    private_key(work / 'ca.key')
    openssl('req', '-x509', '-new', '-key', work / 'ca.key', '-sha256', '-days', CA_DAYS,
            '-subj', '/CN=Oteryn test host CA',
            '-addext', 'basicConstraints=critical,CA:TRUE,pathlen:0',
            '-addext', 'keyUsage=critical,keyCertSign,cRLSign', '-out', work / 'ca.crt')


def issue_leaf(work, stem, dns, usage, ca_key, ca_certificate):
    key, certificate = work / f'{stem}.key', work / f'{stem}.crt'
    request, extensions = work / 'leaf.csr', work / 'leaf.ext'
    private_key(key)
    # Game refuses to start when two of its purposes share a certificate subject.
    openssl('req', '-new', '-key', key, '-subj', f'/CN={dns}', '-out', request)
    # The portal accepts a client only by a single DNS SAN.
    extensions.write_text(f'basicConstraints=critical,CA:FALSE\nsubjectAltName=DNS:{dns}\n'
                          f'extendedKeyUsage={usage}\nkeyUsage=critical,digitalSignature\n'
                          'subjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid\n')
    openssl('x509', '-req', '-in', request, '-CA', ca_certificate, '-CAkey', ca_key,
            '-set_serial', '0x' + secrets.token_hex(16), '-days', LEAF_DAYS, '-sha256',
            '-extfile', extensions, '-out', certificate)
    openssl('verify', '-purpose', 'sslserver' if usage == 'serverAuth' else 'sslclient',
            '-CAfile', ca_certificate, certificate)
    request.unlink()
    extensions.unlink()


def prepare(internal_name, native_name, peers):
    tls, state = ROOT / 'character-services-tls', ROOT / 'character-services-state'
    signer, game = ROOT / 'character-services-ca', ROOT / 'game-peers'
    for path, mode in ((ROOT, 0o700), (tls, 0o755), (state, 0o755), (signer, 0o700), (game, 0o700)):
        directory(path, mode, ROOT_UID)
    for child in ('custody', 'witness'):
        directory(state / child, 0o700, PORTAL_UID)
    public, private = (0o644, ROOT_UID), (0o400, PORTAL_UID)
    ca_key, ca_certificate = signer / 'ca.key', tls / 'ca.crt'
    with tempfile.TemporaryDirectory(prefix='.prepare-', dir=ROOT) as temporary:
        work = Path(temporary)
        create(work, {ca_certificate: public, ca_key: (0o600, ROOT_UID)}, lambda: issue_ca(work))

        def leaf(parent, stem, dns, usage, owner):
            certificate = parent / f'{stem}.crt'
            if usage == 'serverAuth' and os.path.lexists(certificate):
                check_kept(certificate, stat.S_ISREG, 'regular file', *public)
                result = subprocess.run(['openssl', 'x509', '-in', certificate, '-noout', '-ext',
                                         'subjectAltName'], capture_output=True)
                names = result.stdout.splitlines()[1:]
                if result.returncode or len(names) != 1 or names[0].strip() != f'DNS:{dns}'.encode():
                    raise Refusal(f'{certificate} does not cover {dns} as its sole DNS name; '
                                  'move the certificate and key together before reissuing')
            create(work, {parent / f'{stem}.crt': public, parent / f'{stem}.key': owner},
                   lambda: issue_leaf(work, stem, dns, usage, ca_key, ca_certificate))

        leaf(tls, 'internal', internal_name, 'serverAuth', private)
        if native_name:
            leaf(tls, 'native', native_name, 'serverAuth', private)
        for peer in peers:
            leaf(game, peer, peer, 'clientAuth', (0o600, ROOT_UID))

        def gateway_token():
            token = secrets.token_urlsafe(32).encode()
            write(work / 'gateway-token', token)
            write(work / 'gateway-token.sha256', hashlib.sha256(token).hexdigest().encode() + b'\n')

        create(work, {tls / 'gateway-token': private, tls / 'gateway-token.sha256': private}, gateway_token)
        create(work, {tls / 'admission-wrapping.key': private},
               lambda: write(work / 'admission-wrapping.key', secrets.token_bytes(32)))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    parser.add_argument('--internal-name', type=name, required=True,
                        help='DNS name by which Game reaches the portal mTLS listener')
    parser.add_argument('--native-name', type=name,
                        help='issue the native HTTPS certificate from the test CA for this name; '
                             'leave out when that listener has a public certificate')
    parser.add_argument('peers', nargs='+', type=name, metavar='peer',
                        help='one certificate identity per Game purpose')
    args = parser.parse_args(argv)
    try:
        if os.path.lexists(PRODUCTION_STATE):
            raise Refusal(f'{PRODUCTION_STATE} exists: this is the production host')
        if os.geteuid() != 0:
            raise Refusal('run as root')
        names = [args.internal_name, *filter(None, [args.native_name]), *args.peers]
        if len(set(names)) != len(names):
            raise Refusal('each certificate needs its own name')
        os.umask(0o077)
        prepare(args.internal_name, args.native_name, args.peers)
    except Refusal as error:
        print(f'refused: {error}', file=sys.stderr)
        return 1
    except (OSError, subprocess.SubprocessError) as error:
        print(f'failed: {type(error).__name__}', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
