# Oracle ARM64 qualification

Governed by Platform issue #1639 and PR #1640. The owner authorized the complete
existing-state migration and direct oteryn.com DNS/HTTPS on Oracle, without Tunnel.

## Historical qualification inputs

- Historical Platform/gateway: `1194d5548760d9d773a1cebb182bc5986a6a42bf` (retired Laravel deployment)
- Current Game runtime: `77af046ce14c81df6ed6cab03ae693a68acff32c`
- Initial isolated Game qualification: `87f770c87ce17518ba69f5effdbd04725d8a7d06`
- Game runtime and PostgreSQL base images are digest-pinned in these files.

The Game image is built by Oteryn-Game CI, never on this host (owner decision
2026-11-19); `game.Dockerfile` here is the recipe being handed to the Game
repository and is no longer used by `actions-deploy.py`. Its
`runtime` target provides the three Game executables as UID/GID 1001; operations
run in separate one-off containers. The `world-bundle` target exports the pinned
World after verifying compiler input identities and rebuilding the bundle twice.
The archive-only Git index carries compiler inputs, with no synthetic history.

## Container supply chain (issue #1011)

Run the local Oracle deploy checks from the repository root with
`python3 -B -m unittest discover -s deploy/oracle -p 'test_*.py'`. Discovery
includes `test_dockerfile_base_images.py`, which checks Dockerfiles across
`deploy/` and requires SHA-256 digests for external `FROM` images. The check
allows Docker's built-in `scratch` base and references to earlier stages.
Set `OTERYN_EDGE_CADDY` to the pinned Caddy build described in the CI workflow
for the edge integration tests.
The Container supply chain workflow runs this check, checks Compose image pins
and builds, scans and attests the live and staging recipes. The host still
builds the images it runs. [Container supply chain policy](../../docs/security/CONTAINER_SUPPLY_CHAIN.md)
describes the coverage and the remaining step.

## Host preparation

These root-run scripts assume the pinned Platform archive was extracted under
`/opt/oteryn-build/` and the native images have been built. Fetch these deployment
files from one exact reviewed candidate commit; keep them together in an
owner-only directory. Never print the generated environment files or keys.

```bash
bash prepare-platform.sh /opt/oteryn-build/<reviewed-platform-checkout>
OTERYN_GAME_IMAGE=oteryn-game:<40-hex sha>-arm64 bash prepare-game.sh
python3 check-game-db.py
```

The Game image is never built here. For the first install, load the
`image.tar` of Game CI artifact `oteryn-game-image-<sha>` (`docker load`) and
name it in `OTERYN_GAME_IMAGE`; `prepare-game.sh` refuses a malformed name or an
image whose architecture or revision label differs, migrates with it and, only
when `/opt/oteryn-oracle/game-runtime.compose.yml` is absent, installs that file
with both image declarations set to it. Later releases go only through
`actions-deploy.py game deploy-image`, which needs this installed, ready Game.
The name ends in the Docker host's own architecture: `-arm64` on Oracle, `-amd64`
on an amd64 [test host](#test-host). The other one is refused.
The Game image carries its own inputs under `/opt/oteryn-game`: the World
bundle `world.otbundle`, the NPC data project `npc-data/` with its
`PROJECT_SHA256`, and the gameplay manifest named by the image's own
`OTERYN_NATIVE_GAMEPLAY_MANIFEST`. The runtime compose mounts nothing there, sets
no manifest path and reads `--npc-data-sha256` from the image at start, so
`deploy-image`, which swaps only the image lines, keeps inputs and pins in step.
The host `node.toml` names the bundle as
`[world_bundle] path = "/opt/oteryn-game/world.otbundle"`.

`prepare-platform.sh` validates operator-supplied Rust application and migration
configuration and starts the Rust roles described below. PostgreSQL provisioning,
TLS, split roles, WAL and backup retention remain independently managed. It never
resets an existing database or witness.

`prepare-game-db.py` creates configuration once and refuses to replace it. Its
CA private key remains outside all container mounts. The Game store has a separate
internal Docker subnet (`172.30.84.0/24`, checked for overlap on this host), no
published database port, SCRAM / TLS-only authentication, non-superuser login
roles and retained WAL archive. `prepare-game.sh` starts it and runs the shipped
migration executable over verify-full TLS as the schema owner. It starts no node.
`check-game-db.py` proves the runtime role cannot perform DDL and rejects
plaintext and an unknown CA, without printing credentials.

Game migrations use six more NOLOGIN groups, and the runtime login may set three
logging parameters. A new database gets them from its init script. For an existing one,
`prepare-game.sh` runs `prepare-game-db.py ensure-roles` before it migrates: one
transaction that adds what is missing and changes nothing on a second run.
`actions-deploy.py` does not run it. On the production host, install the reviewed
`prepare-game-db.py` and run it once by hand, as root, before the first Game release
that needs these roles:

```bash
python3 /opt/oteryn-oracle/prepare-game-db.py ensure-roles
```

### Game PostgreSQL TLS maintenance

Fresh configuration issues a 10-year CA. Install the reviewed
`prepare-game-db.py` under `/opt/oteryn-oracle` and the separate
`oteryn-game-db-certificate.service` and `oteryn-game-db-certificate.timer`
under `/etc/systemd/system`. The timer is required: without it the first server
certificate expires after 30 days and Game loses its database. With the database
provisioned, run as root:

```bash
systemctl daemon-reload
systemctl start oteryn-game-db-certificate.service
systemctl enable --now oteryn-game-db-certificate.timer
```

The daily timer renews a 30-day leaf when it is within seven days of expiry.
It signs for `game-postgres` with the retained CA and server key, verifies the
chain and name, replaces the mounted certificate atomically, then sends
PostgreSQL SIGHUP. The reload marker remains until a fresh TLS connection
inside the PostgreSQL container verifies the retained CA, hostname and exact
published leaf. Failed signals and failed verification are retried on the next
run. If the container is stopped, the marker stays pending until a run can
verify the listener. With a fresh disk leaf and no marker, the timer still
checks the listener and retries the reload if they differ. This timer is
separate from the public Game TLS timer.

Run `python3 deploy/oracle/game_db_certificate_pg_tests.py -v` to exercise
renewal and the roles against a disposable container using the pinned PostgreSQL image.

For an existing 30-day CA, first run
`python3 /opt/oteryn-oracle/prepare-game-db.py extend-ca` as root. It extends the
same CA identity without changing its key, and updates the CA bundle used by
migrations and database checks. Before the original expiry, distribute the
updated `/opt/oteryn-oracle/game-db/client/ca.crt` to the database
`root_ca_file` paths used by the retained Game runtime and ops settings. Reload
client trust through the normal Game supervisor lifecycle and verify new
connections with hostname verification. Then start and enable the timer as
above. Keep runtime verify-full TLS enabled during the transition.

## Historical verified target results

- Platform, gateway and Game native ARM64 builds passed.
- Platform home/login and gateway readiness return HTTP 200.
- Platform PostgreSQL, scheduler and backup sidecar are healthy.
- Forced Platform WAL archive, physical base backup and logical dump passed.
- Game PostgreSQL TLS 1.3 / verify-full passed; 77 migrations applied.
- Migrated deployed World digest: `1b04cc35a65bcced64dbc933fcb5ac9adad426a369149bb8c170b1aa80d04406`.
- Gameplay manifest and NPC catalogue staged with their shipped digest checks.

## Native bootstrap boundary

The coherent frozen-source migration and both isolated logical restores passed.
Game launch, scope assignment, readiness, receipt-backed web Character creation
and a real controlled restart passed. Platform post-migration physical and logical
backups passed. Browser Account Center repair is merged as PR #1642 and the real owned roster passed; native client
entry remains a separate acceptance item. Never start a second authoritative writer
against retained NAS data.

The fresh-store first-publication route is Synology-specific. It is not used for
this existing-state migration: transfer source trust and its independently
retained custody coherently, then validate them through the shipped read-only
observation and signing self-check. Never manufacture a fresh trust profile,
replace canonical source identities or reset independent floors.

## Direct public edge

Apply `public-platform.compose.yml` with the pinned Platform Compose contract,
and `edge.compose.yml` with `Caddyfile`. Only Caddy publishes 80/443; database,
PHP and internal proxy listeners remain private. The trusted edge and internal
proxy have exact addresses 172.18.0.10 and 172.18.0.5. Canonical APP_URL is
https://oteryn.com with Secure cookies. Certificates persist in named volumes.
`oteryn.com`, `www.oteryn.com`, `api.oteryn.com` and `ssh.oteryn.com` are proxied
CNAMEs to the Cloudflare Tunnel. `game.oteryn.com` is a DNS-only A record for
158.180.58.90. Gateway and login retain their DNS-only records for that address.
Existing mail records are preserved.

Native Game shares :443. The edge image (`edge.Dockerfile`: stock Caddy 2.11.7
plus caddy-l4 v0.1.3, both pinned) runs a layer4 listener wrapper ahead of TLS:
a connection whose ClientHello names SNI `game.oteryn.com` and offers ALPN
`oteryn-game/1` is relayed as raw TCP to the Game node at 172.18.0.11:7172 on
the private network. The edge does not terminate it and sends no PROXY header,
so the node sees the edge address, not the client's. Everything else reaches the
HTTP app unchanged. The Game listener is not published on the host. The route
the Platform publishes is host `game.oteryn.com`, port 443, TLS name
`game.oteryn.com`. The HTTPS response for that host is not gameplay readiness.

Build the edge image on the host before switching:
`docker build -f deploy/oracle/edge.Dockerfile -t oteryn-edge:2.11.7-l4-0.1.3 deploy/oracle`,
then `docker compose -f edge.compose.yml up -d`. Rollback: set the edge image back
to the stock `caddy:2-alpine@sha256:003a97808e781aa9f7e75cc2f43d34d461099031faf5e20faefb9f61126836f0`,
remove the `listener_wrappers` block from `Caddyfile` and recreate the edge. The
stock image rejects that block, so change both together.

### Cloudflare Tunnel

`oteryn.com`, `www.oteryn.com` and `api.oteryn.com` route through the
Cloudflare Tunnel `oteryn-portal`.
`tunnel.compose.yml` runs the pinned `cloudflared` at the fixed private address
172.18.0.20 and opens outbound connections to Cloudflare. The `Caddyfile`
trusts forwarding only from that peer. The apex and API guards abort requests
from any other peer before site `handle` blocks run. Cloudflare Access restricts
`ssh.oteryn.com` to the owner. Host SSH on TCP port 22 is reachable only from
`172.16.0.0/12`, `10.0.0.0/24`, and through the tunnel.

The private host directory `/opt/oteryn-oracle/tunnel/` (mode 700, owner 65532)
holds `config.yml` and the tunnel credentials JSON. Ingress first sends
`^/\.well-known/acme-challenge/` to `http://172.18.0.10:80`, then routes
`oteryn.com`, `www.oteryn.com` and `api.oteryn.com` in that order to
`https://172.18.0.10:443` with `originRequest.originServerName` set to each
rule's hostname. Next, `ssh.oteryn.com` routes to `ssh://<host>:22`. The final
rule returns `http_status:404`. See [EDGE_TUNNEL.md](EDGE_TUNNEL.md) for the
ingress configuration.

The account `cert.pem` from `cloudflared tunnel login` stays in a separate
root-only directory and is mounted only into one-off
`cloudflared tunnel ... route dns` runs. Start with
`docker compose -f tunnel.compose.yml up -d` and wait for four registered
connections in its log before changing DNS. The four tunnel hostnames use
proxied CNAMEs to `<tunnel id>.cfargotunnel.com`. The
`route dns --overwrite-dns` command replaces only a CNAME. Change an existing
A record to the corresponding CNAME in place.

The ACME path rule makes certificate issuance and renewal independent of the
current origin certificate: Let's Encrypt validates HTTP-01 through Cloudflare and
the tunnel to Caddy's port 80 (TLS-ALPN-01 cannot pass the proxy). Verified on
2026-11-21 by issuing a staging certificate for a temporary tunnel-only host; the
TLS hop to `:443` alone answered 502 to the validation while that host had no
certificate.

### Machine API host

`api.oteryn.com` has its own ACME certificate and is served only through
the Cloudflare Tunnel. Cloudflare serves the machine paths without challenges.
The site passes `/v1/game-auth/tickets` (rewritten as on the apex),
`/oauth/token`, `/api/v1/*`, `/v1/client/directory` and `/updates/*` to the portal.
`/v1/client/channel-probes` is reserved pending a Portal handler. The machine
host returns 404 for unmatched paths. Browser steps such as `/oauth/authorize` stay on `oteryn.com`.
The portal applies its own authentication and rate limits. The same paths keep
working on `oteryn.com` until every native client uses the API host.

Recreating `portal` also requires recreating `portal-gateway`, which shares its
network namespace; otherwise the gateway keeps a stale namespace and answers 502.

## Existing NAS state migration

The source has existing signed trust, six identities and two Game Characters.
Migrate the databases and independently retained custody together after freezing
all source writers; never initialize new trust over the existing source history.
Keep the fresh Oracle qualification databases as separate private rollback copies.
Preserve source canonical AccountId, CharacterId, WorldId, floors, fences, signing
keys and append-only evidence. Change endpoints only through shipped Registry and
Game ops commands, advancing descriptor/assignment/projection revisions as required.
A migration is not complete until real account, Character and native client checks
pass. The earlier fresh-store bootstrap candidate is retained in Git history only;
it is not used to replace migrated NAS state.

## Game runtime and restart ownership

`game-runtime.compose.yml` runs the non-root native Game node and a separate
root-only one-off ops container. No Game port is published on the host; gameplay
reaches 172.18.0.11:7172 only through the edge's :443 relay. Internal mTLS
uses `internal-mtls.compose.yml` to remove the NAS host port and give the listener
private Docker address 172.18.0.12. The host mounts `/opt/oteryn-game` at
`/srv/oteryn/game` and the separate root ops directory `/opt/oteryn-game-ops` at
`/srv/oteryn/game-ops` (the retired NAS `/volume1/...` container paths are gone);
`node.toml` and `ops.toml` must name these container paths; Game content comes
from the image (`/opt/oteryn-game`), never from the host.

Install the shipped `oteryn-game.service` only after the final coherent source
transfer, new endpoint descriptor issuance, forward projection resync and the
root-owned migration baseline are qualified. `game-supervisor.py` issues a new
durable launch authorization superseding the retained node, records the new
registered incarnation, replaces/reports its assignment, and waits for readiness.
After a lost Docker response, the supervisor observes the retained launch cycle
or waits for the named ops container to finish before reconciling its exact
file. It retries failed inspections and unreadable logs in the current phase.
A confirmed registration gap or an unresolved outcome leaves a reconciliation
marker and stops. Docker restart is off for the node. Systemd owns the
controller at boot. Other services retain their normal Docker restart policies.

Game that cannot reach the portal at its start exits before it registers. Its launch
authorization is then spent and only the reconciliation marker remains. With
`OTERYN_GAME_PORTAL_LISTENER=<IPv4 address>:<port>` in its environment the supervisor
first waits until the portal's mTLS listener completes a TLS handshake: before it
issues an authorization and again before it starts the container. It logs
`oracle_game_waiting_for_portal`. After two minutes it exits with status 1, without a
marker and with nothing spent, and systemd tries again after 30 seconds. A launch that
was already attempted is never repeated or held. Without the variable there is no wait;
the production unit does not set it.

Premium settings (Game `OTERYN_PREMIUM_*`) come from the optional root-owned file
`/opt/oteryn-oracle/game-premium.env`, mode 0600, one literal `KEY=VALUE` per line.
Compose gives it to the `game` service only, from the next incarnation. Without the
file, or without these settings, every account counts as Free and Game keeps running.
The Game coordinator supplies the names and values. Give file paths, never the content
of a key; a path must be one that the container sees, below `/srv/oteryn/game`, and
readable by UID 1001. An installed `game-runtime.compose.yml` from before this file
needs the new `env_file` lines first. After every change of the file, check it before
the next Game start; a line that Compose cannot read stops the launch after its
authorization is spent:

```sh
docker compose -f /opt/oteryn-oracle/game-runtime.compose.yml config --quiet
```

Step-pacing receipts (Game `OTERYN_STEP_WAIT_RECEIPTS`) stay off by default.
For each new incarnation the controller reads the owner marker
`/opt/oteryn-game/run/step-wait-receipts` (Game `BASE/run/step-wait-receipts`)
and exports `OTERYN_STEP_WAIT_RECEIPTS=1` to the `game` service only when that
path is a regular, non-symlink file whose entire content is exactly `1` or `1`
plus one newline; otherwise it exports `0`. The value is logged as
`oracle_game_step_wait_receipts=<0|1>` and visible as the container label
`io.oteryn.step-wait-receipts`. Game reads the switch once per process, so enable
or roll back by writing or removing the marker and then
`systemctl restart oteryn-game.service`, which issues a fresh durable incarnation.

The certificate timer checks Caddy's renewed `game.oteryn.com` certificate daily,
installs its private pair as UID 1001 mode 0600 and restarts through that same
durable controller only when bytes changed. The certificate and key are read
without following symlinks and validated together, for the hostname and current
validity, from the exact captured bytes. A refresh failure retains the serving
node and reports failure. A new launch can use a valid installed pair when
Caddy's files are temporarily unusable. With neither pair usable, the supervisor
exits for a systemd retry before it issues a launch authorization. Focused
controller custody tests:
`python3 deploy/oracle/test_game_supervisor.py`. Real launch/restart acceptance is
separate from those unit tests and must be recorded against the target host.

Migration extraction must restore original numeric UID/GID and ordinary directory
mode bits from the verified source archive after safe extraction. Python's data
filter deliberately removes directory metadata; retaining its default 0700 on
root-owned World/runtime parents blocks the non-root service. Keep root-owned
state/fence parents at 0755, service runtime directories at 0700 and private files
at 0600. No ownership or mode bypass in Game is authorized.

The frozen final archive SHA256 is
`f52f41c5fea21b2d02e9ef1f4080d9f2fed06b037e66b605c9d4a00d98e544c3`.
Source writer containers and deployment runners are stopped with restart disabled.
Existing source database/backup containers remain available as retained evidence.
Oracle has accepted new writes: rollback requires a controlled reverse transfer,
not simply restarting the stale NAS writers. Fresh Oracle qualification databases
remain separately retained. `migrated-storage.compose.yml` selects the canonical
migrated Platform volume; include it on every subsequent Platform reconciliation.


## Oracle Actions operations

`oracle-operations.yml` replaces NAS deployment on Oracle. It is restricted to
protected main, the component runner group, exact Oracle runner name, ARM64 and
uid1001. Both runners use the pinned upstream 2.338.0 ARM64 distribution, retain
separate private registration volumes and restart automatically with Docker.
Neither runner has a Docker socket, host runtime mount, published port or host
secret. A local SSH key has a root-owned forced command restricted to its single
component, no shell/PTY/forwarding, with independently pinned SSH host identity.

Install `actions-deploy.py` root-owned under `/opt/oteryn-oracle`, not in a runner
writable mount. `status` only reads readiness. A Platform release requires
exact current protected main, its latest GitHub Actions aggregate success and the
ARM64 image that CI built, scanned and attested for that commit. It rechecks
after the image transfer, backs up, preserves root-owned private
configuration and migrates through the existing owner connection. Platform keeps
all three Oracle overrides, including the canonical migrated storage volume.
Game keeps deployed World/content and routes every restart through the durable
controller. The runner checks the shared GitHub API budget before stopping
either component. If the budget is too low, retry after it resets. GitHub can
still reject later calls if other clients use the same quota. The host wrapper
uses `curl` for bounded GitHub requests.
Platform uses the verified pre-migration restore point described below. Game
checks the aggregate gate, exact workflow and protected main again after
migration. A refusal leaves the migrated database and pending journal fenced
for operator reconciliation. Install the updated supervisor with the wrapper.
The supervisor refuses launches during a pending Game deployment until the
wrapper authorizes a launch in the same boot within the recorded deadline.
The runner never installs or upgrades the root wrapper/controller itself.

Before enabling these runners, disable the retired Synology runtime workflows,
Synology image/deploy-runner builders and Tunnel endpoint mutation workflows in
GitHub Actions, retaining their source and historical runs. They are incompatible
with Oracle's configuration and must not be re-enabled as an Oracle deployment
path. Preserve unrelated hosted CI and Atlas runners. NAS writers and runners
remain stopped with restart disabled. Re-registration tokens are one-use inputs,
never persistent runner environment variables.

Run `Oracle Operations` on main with action `status` for acceptance, then action
`deploy` and an exact qualified main SHA for a release. The forced command checks
that SHA independently of workflow inputs. Source/image provenance and failures
are retained privately in `/opt/oteryn-oracle/state/actions`. A successful workflow
is deployment/readiness evidence, not native gameplay acceptance.

`oteryn-game-backup.timer` performs daily physical and logical backups in the
separate Game backup spool. It needs the local-only HBA rule
`local replication postgres peer`, which a new database has, and the `daily` spool
directory, which `prepare-game.sh` creates. Add the rule by hand to a database
prepared before that:

```bash
hba=/opt/oteryn-oracle/game-db/config/pg_hba.conf
grep -qE '^local +replication +postgres +peer' "$hba" ||
  sed -i '/^local all postgres peer$/a local replication postgres peer' "$hba"
docker kill --signal HUP oteryn-oracle-game-postgres-1
```

This opens no network replication endpoint. Physical backups are extracted and
verified with `pg_verifybackup`, including WAL; logical archives must pass
`pg_restore --list`. Keep failed partials for diagnosis and retain completed
migration-era backups until an explicit retention decision. The timer is enabled
and persistent; the first verified backup completed 20261015T220119Z.

## Platform PostgreSQL backup

Install `platform-backup.py` root-owned with mode 0700 in `/opt/oteryn-oracle/`
and `oteryn-platform-backup.service` and `oteryn-platform-backup.timer` in
`/etc/systemd/system/`. The job uses the Portal container's local socket as
`oteryn_portal`. For peer authentication on the replication connection, configure
`local replication oteryn_portal peer map=portal_backup` in `pg_hba.conf`
and `portal_backup postgres oteryn_portal` in `pg_ident.conf`, then reload
PostgreSQL. After `systemctl daemon-reload`, start
`oteryn-platform-backup.service` for the initial backup and enable the daily
02:30 UTC schedule with `systemctl enable --now oteryn-platform-backup.timer`.

Verified physical backups and custom-format dumps appear under `base/` and
`dump/` in `oteryn-oracle_postgres_backup`. Leave room to extract the physical
backup on the same volume. Failed runs keep hidden partial directories for
diagnosis. Check `/opt/oteryn-oracle/state/platform-backup/platform-backup.json`
for the last run's result.

## Platform PostgreSQL off-NAS copy (#1626)

The owner selects a destination that survives loss of the backup spool and its
host. The Platform jobs use a dedicated configured rclone remote and encrypt
completed `base/`, `wal/` and `dump/` artifacts with age before upload. Defaults
are a **5-minute RPO**, a **4-hour RTO**, **14 days of PITR retention**, and a
**monthly** restore drill.

### Configure the copy and recovery hosts

Install Python 3, rclone, age, Docker and the pinned PostgreSQL image used by
`game-db.compose.yml`. Install `offsite-backup.py` and `restore-test.py` under
`/opt/oteryn-oracle/`. On each host, create `/etc/oteryn/platform-offsite/` with
mode 0700. Use one value per file, mode 0600, owned by root.

| File | Value |
| --- | --- |
| `destination` | Required on both hosts. An rclone remote alias and dedicated path in `remote:path` form. Provision its `oteryn-pg-v1` subdirectory if the backend requires it. |
| `rclone-config-file` | Required on both hosts. Absolute path to the private rclone configuration for the selected transport. Scope copy access to the dedicated path and give the recovery host read-only access. |
| `recipient-file` | Copy host. Absolute path to the file containing the public age recipient. |
| `identity-file` | Recovery host. Absolute path to the age private identity file. |
| `platform-volume` | Copy host. Docker spool volume override. The default is `oteryn-oracle_postgres_backup`. |
| `database` | Recovery host. Database name inside the backup. The default is `portal`. |
| `role` | Recovery host. Existing database role with read access to the probe tables. The default is `oteryn_portal`. The isolated drill authenticates it with a local peer map. |

Use mode 0600 on the files referenced by these paths as well. Generate the key
pair with `age-keygen` on the recovery side. Keep the private identity and a
separate escrow copy outside the database host and separate from the database
credentials. Place the public recipient file on the copy host. Keep destination
credentials in the private rclone configuration. Use absolute paths for any
credential files referenced by that configuration.

Install the `oteryn-platform-offsite-backup` service and timer on the copy host.
Verify the database is archiving WAL to the Platform spool with
`archive_timeout` at 60 seconds or less. After the first verified base and dump
appear, start the copy and enable its timer.

```bash
systemctl daemon-reload
systemctl start oteryn-platform-offsite-backup.service
systemctl enable --now oteryn-platform-offsite-backup.timer
```

The copy runs every minute, prioritizing WAL. It retains base backups and dumps
for 14 days, the most recent base needed to reach the start of that window,
the WAL from that base onward, and timeline history. It can seed the history
still present locally. Use retention controls that preserve the anchor base and
its WAL. A refused delete fails the run and is retried automatically.

Monitor `/opt/oteryn-oracle/state/platform-offsite/offsite-backup.json` for
failures, a stale `finished_at`, and a stale `latest_archived_wal_at` during
database activity. Check the archiver and upload duration if active WAL falls
more than five minutes behind. A quiet database can legitimately have no new
archived segment. Large seed uploads or slow transfers can delay the next
copy. Confirm the target with a timed restore.

### Run and record the off-NAS drill

Use an isolated recovery host, with space for the encrypted and decrypted
artifacts and an unpacked scratch database. Transfer a current protected backup
of `/opt/oteryn-oracle/state/platform-offsite/receipts.sqlite3` to the same path
on the recovery host. Use SQLite's online backup command or copy it while the
copy service is stopped. Keep a current copy in independent custody as part of
backup operations. The receipts bind the plaintext and ciphertext hashes and
are required to authenticate the selected objects. Keep the recovery copy of
the receipt database and its parent directory root-only. Refresh it after a
successful copy immediately before the drill.

Install the `oteryn-platform-offsite-restore` service and timer on the recovery
host. Keep the receipt refresh in the recovery host's monthly drill procedure.

```bash
systemctl daemon-reload
systemctl start oteryn-platform-offsite-restore.service
systemctl enable --now oteryn-platform-offsite-restore.timer
```

The drill matches one receipt snapshot against the destination inventory. It
chooses a base that completed before the time five minutes before the run
started, then downloads, verifies and decrypts that base, the matching archived
WAL and the latest matching logical dump. The script verifies
producer checksums and `pg_verifybackup`, requires promotion after replaying
archived WAL at the target, runs the existing table count and migration
queries, and reads the logical dump with `pg_restore`. Its network-isolated
scratch database and volume are removed at the end. For a useful test, run
during a period with WAL archived and copied beyond the target. An idle database
or delayed archive can leave PostgreSQL without the WAL needed to reach it.

Record the dated result from
`/opt/oteryn-oracle/state/platform-offsite/restore-test.json`, including the
target, elapsed restore time, WAL count, table counts and latest migration.
A passing run within four hours demonstrates the configured recovery targets
for that drill. Include any receipt transfer or host setup time when measuring
the full incident recovery time.

## Off-site backup and restore test

1. Enable **R2 Object Storage** in the Cloudflare dashboard. Create the private
   bucket `oteryn-backups`. Create an R2 API token with **Object Read & Write**
   access limited to that bucket. Save the S3 endpoint shown in the dashboard,
   access key ID, and secret access key.
2. On a separate operator machine, run `age-keygen -o oteryn-restore.agekey` and
   export the public key with `age-keygen -y oteryn-restore.agekey`. Keep the
   private key offline with a separate recovery copy. Transfer only the public
   key to the Oracle server.
3. On Oracle, install Python 3, `age`, and a version of `rclone` with the
   Cloudflare S3 provider. As root, create `/etc/oteryn/offsite/` with mode 0700.
   Create these root-owned mode 0600 files. Each holds one value.

   | File | Value |
   | --- | --- |
   | `endpoint` | Account S3 API HTTPS endpoint from the dashboard |
   | `bucket` | `oteryn-backups` |
   | `access-key-id` | Scoped token's S3 access key ID |
   | `secret-access-key` | Scoped token's S3 secret access key |
   | `age-recipient` | Public `age1…` recipient |

   The jobs read the Docker backup volumes `oteryn-oracle_postgres_backup` and
   `oteryn-oracle-game_game_backup` on the host. Confirm the Platform sidecar's
   volume at `/var/lib/oteryn-postgres-backup`. If it has a different name, put
   the name in `/etc/oteryn/offsite/platform-volume` with mode 0600. The Platform
   spool uses `wal/`, `base/<stamp>/`, and `dump/<stamp>/`. The Game spool uses
   `wal/` and `daily/<stamp>/`. A different PostgreSQL system can reuse WAL
   names. When changing systems, stop both jobs, preserve the old bucket and
   its receipt database for recovery, and seed a separate bucket with a fresh
   receipt database.

   The Platform drill counts `public.accounts` and `public.account_characters`.
   The default Game probe counts `admin_read.characters`. Both default to the
   latest successful version in `public._sqlx_migrations`. If the deployed Game
   schema uses other relations, supply one line of JSON in a root-owned
   mode 0600 `/etc/oteryn/offsite/game-probes.json`. Set `tables` to a list of
   schema-qualified relations to count and `migrations` to the schema-qualified
   migration relation. For a custom migration relation, expose applied
   migration versions in an integer `version` column.
4. Install both scripts in `/opt/oteryn-oracle/` and both service/timer pairs
   in `/etc/systemd/system/`. Pull the same pinned PostgreSQL 18.6 image used by
   `game-db.compose.yml`. Allow scratch space for staged files, their tar and
   ciphertext, and one unpacked cluster with its replay WAL. Start the initial
   upload and restore drill, then enable both timers.

   ```bash
   systemctl daemon-reload
   systemctl start oteryn-offsite-backup.service
   systemctl start oteryn-restore-test.service
   systemctl enable --now oteryn-offsite-backup.timer oteryn-restore-test.timer
   ```

### Copy, retention, and verification

The hourly job writes one age-encrypted tar per completed base backup, logical
dump, or WAL and SHA-256 pair. Platform uses the sidecar's published checksums.
For Game, which publishes physical backups and dumps by rename, the job checks
the SHA-256 of the staged bytes against the source and runs `pg_verifybackup`
or reads the full dump with `pg_restore --file=/dev/null` before encryption.
Object keys encode the cluster, artifact name, timestamps, and hashes.
Bucket access remains private.

Retention keeps every base backup and WAL in the last 35 days, one earlier base
on the archived timeline and the WAL needed to bridge into that window, and
the newest base per UTC calendar month across the current and preceding eleven
months. It keeps timeline history and retains logical dumps for 35 days. Older monthly bases
include their streamed WAL and can be restored to the end of the base backup.
The first run can seed only the history still available locally. Remote
retention is independent of local spool pruning. The publisher records the
verified manifest WAL ranges and timeline history alongside the upload receipts.
It backfills this information for legacy objects whose local files still match
their receipts. If it cannot establish a compatible base before the window,
it keeps the cluster's physical bases and WAL until a bridge can be established.

Enable Cloudflare **Bucket Locks** for the backup prefix where available. Set
minimum lock periods that support the retention policy. R2 measures
age-based locks from upload, so seeding older local artifacts can delay
scheduled deletions. A refused delete fails the job and is retried on a later
run. Use the provider's lock controls and keep lifecycle expiration rules off
this prefix so retention preserves the bridge and monthly bases.

The weekly job runs Sunday at 04:10 UTC. It restores both databases to ten
minutes before the run started in isolated PostgreSQL 18.6 containers using
scratch volumes. It downloads and hashes the encrypted base and every archived
WAL object used, comparing them with root-owned upload receipts and with
checksums of the local artifacts used for recovery. If the local standalone
timeline history has been pruned, the drill can use history from the streamed
WAL of a base whose upload receipt and encrypted bytes it verifies. The drill
skips segments before the selected base's start WAL. A lost checksum file on an
unused segment does not fail it; each replayed segment still needs its checksum.
It runs `pg_verifybackup`, requires promotion at the configured target, and
records the table counts and latest migration versions before removing the
scratch resources. Recovery
needs an archived transaction past the target. If the databases are idle or
archiving or upload is delayed, the job can fail until sufficient WAL arrives
and is copied. The Platform probe connects to `portal` as `oteryn_portal`.
For a retained layout, set `platform-database` and/or `platform-role` in
`/etc/oteryn/offsite/` using the same ownership and mode as the other
off-site configuration files. The probe role must be able to read the sanity
tables and migration ledger in the restored database.

Monitor both systemd units for failure and check the timestamps and `ok` in
`/opt/oteryn-oracle/state/offsite/offsite-backup.json` and `restore-test.json`.
Preserve a protected copy of `receipts.sqlite3` from that same state directory
while both jobs are stopped. The receipts bind local plaintext hashes to
uploaded ciphertext hashes and contain no R2 credentials or restore key.

### Recovery from R2

Use an isolated operator machine with the offline age identity, separately
configured bucket access, and a reviewed copy of `offsite-backup.py`. For each
cluster, record the target UTC timestamp and the intended PostgreSQL timeline
from incident and rollback records before selecting a base. Use the target
timeline's archived history to follow its ancestry. The highest timeline in the
bucket can be different from the timeline intended for the incident.

List `oteryn-pg-v1/` with rclone. Consider bases whose **completion timestamp**
(the key component after the base name) is strictly before the target. Work
from newest completion to oldest. Download each candidate into a separate
private directory. Download the intended timeline's WAL history and the WAL
segments along its ancestry. Compare each download's SHA-256 with the second
hash in its object key and check it against the preserved receipts when available.
Decrypt and extract each object in private scratch space.

```bash
age --decrypt -i /secure/operator/oteryn-restore.agekey -o payload.tar download.tar.age
tar -xf payload.tar -C /private/recovery/candidate
```

Verify the archived WAL SHA-256 pairs and Platform `SHA256SUMS`. For timeline
2, decompress the verified `00000002.history.gz` and check every WAL range in
the candidate's manifest before accepting the base.

```bash
gzip -dc /private/recovery/wal/00000002.history.gz > /private/recovery/00000002.history
python3 offsite-backup.py check-base --timeline 2 --history /private/recovery/00000002.history /private/recovery/candidate
```

Use the intended timeline number and corresponding history file. For timeline
1, pass `--timeline 1` and omit `--history`. An incompatible candidate (exit 1)
requires checking the next older candidate. An invalid manifest or history
(exit 2) requires rechecking the evidence. Stop if no candidate is compatible
or the necessary WAL is unavailable.

Unpack the selected `base.tar.gz` and `pg_wal.tar.gz` (the latter into
`pg_wal/`), copy in `backup_manifest`, and run PostgreSQL 18.6
`pg_verifybackup`. Configure a network-isolated scratch instance with
`recovery.signal`, a checksum-validating `restore_command`,
`recovery_target_timeline` set to the explicitly checked timeline, and the
incident recovery target. For a monthly base outside the WAL window, use
`recovery_target = 'immediate'` on the base's own timeline to reach the end of
that base. Confirm promotion, counts, and migration version before using the
recovered data.


Oracle releases use root-private component candidate/current JSON journals in
`state/actions`, including exact source, image IDs, schema contract and durable
prepared/schema_unknown/schema_known/ready phases. The migrated Oracle host has
no legacy NAS release/schema-state files; no such history is invented. Before
migration the journal is fsynced as unknown; on success it is fsynced as known.
Only actual health, expected images and a new Game incarnation promote current
and a success receipt. A qualified retry for the same Game SHA and image can
resume `prepared` using its retained predecessor and backup. It must confirm
that the service is inactive and the predecessor container has stopped before
migration. Other retained candidates require explicit operator reconciliation.
A successful receipt never authorizes retry through an unresolved candidate.
Legacy NAS recovery workflows remain disabled.
Main protection, aggregate success and the approved active workflow are rechecked
after backup and before migration. A still-running old Game prevents migration.
Platform readiness includes the Rust worker as well as web/gateway/databases.


Operator prerequisites for Actions deployment: host Git, curl, Python3, Docker
and Compose v2 with YAML `!reset` support must be installed. Runner tools do not
install host packages.
The adapter gives only public Git child processes umask022, so copied source is
readable by the non-root Rust image USER; private operator writes retain077.
Before stopping writers it runs the Rust `check-image` command in an isolated
candidate container inheriting its real USER and WORKDIR, then repeats it with
the retained web service's effective Compose configuration and networking
disabled. Missing or unreadable required stylesheets or browser scripts fail
before backup, writer stop or migration. Preserve failed deployment records and reconcile
against the predeployment backup/schema and actual runtime before retry; a failed
image preflight is not evidence that a schema migration committed.

### Runner deploy of the live portal (/opt/oteryn-portal)

For an incident, use the [Platform incident and recovery runbook](../../docs/operations/INCIDENT_RECOVERY_RUNBOOK.md)
for status, isolation, release-journal reconciliation, and the off-host
handover. Before relying on the [R2 restore procedure](#recovery-from-r2),
verify the Platform spool and WAL receipts against the live `portal-pg`
cluster. Before migrating, the runner preserves its verified physical restore
point in both the private deploy state and the configured Platform off-site
spool. Install `offsite-backup.py` alongside the deployment helper. The hourly
publisher uploads this base and the archived WAL through its usual receipt and
ciphertext checks. After a rollback, check that the publisher has copied the
restore point and new timeline WAL before relying on off-host recovery.

The `platform` branch of `actions-deploy.py` deploys the live portal layout on
oteryn-vps. It operates on the installed layout and migrates its database during the
maintenance window.

The Platform workflow sends
`deploy-image <40-character SHA> <run ID> <run attempt> <artifact ID>` with the
artifact zip on stdin, see below. Install the reviewed root-owned helper before
the first release through this workflow: an older helper refuses the command,
and this helper refuses `deploy` and `deploy-signup-legal-v1`, which built the
image on the host. Neither refusal changes anything on the host.

When `OTERYN_ACCOUNT_EMAIL_CHANGE=true`, keep an explicit `OTERYN_SMTP_FROM`
in the retained worker environment while a rollback may restore an image that
requires it. The runner checks the effective worker configuration before
stopping services. Coordinate retained environment changes under
`state/actions/deployment.lock`.

### Game login budget

`PORTAL_NATIVE_ADMISSION_REQUESTS_PER_MINUTE` in the live portal's environment
sets how many game login requests all players together may make in a minute. The
default is 600 and the highest value is 2000. With a value outside its range the
portal refuses every game login, and its login readiness check fails.

For a value above 600, install the new binary first, then raise the setting.
Lower the setting before going back to an older binary, because an older one
refuses every login above 600. The automatic rollback of a deploy restores the
older image and keeps the setting, so raise the setting only after the deploy
has finished.

The Gateway remembers every login attempt for 12 hours, up to 100,000 of them,
and then refuses new ones. A steady 2000 logins a minute fill that table in about
50 minutes, so use a high value for short peaks only.

### Portal image artifact (deploy-image)

The host runs the image that CI built, scanned and attested. It never builds the
Portal. `Container supply chain` uploads the artifact `oracle-portal-image` for
every push to `main`. It holds exactly `image.tar`, the `docker save` output of
the single tag `oteryn-portal:<sha8>-arm64`.

1. The hosted `verify_image` job of `Oracle Operations` picks the newest
   successful supply-chain run of the exact commit on `main`. It checks the
   attestation of `image.tar` with `gh attestation verify`: signing workflow,
   source ref, source commit and a GitHub-hosted runner.
2. After the environment approval, the runner downloads the zip and streams it to
   the forced command.
3. The host applies the same size limits, digest, tag, architecture and revision
   checks as for Game below. It also requires the producing run to be a successful
   push or manual run of `container-supply-chain.yml` on `main` for that commit,
   with successful `build-deployed (oracle-portal)`, `scan (oracle-portal)` and
   `provenance` jobs, and a successful `verify_image` job in the deploying run.

Any missing or unreachable answer refuses the release before maintenance starts.
The host does not check the signature itself. It relies on GitHub's API and on
the `verify_image` job.

Wait for the supply-chain run of the commit before dispatching a release. The
archives of `main` stay for 30 days. If the archive has expired, or a newer build
with current distribution packages is wanted, dispatch `Container supply chain`
on `main` first. A release needs GitHub to be available. An operator recovers
without it through the retained predecessor image and restore point.

### Game image artifact (deploy-image)

The `game` forced command accepts only `status` and
`deploy-image <sha> <run> <attempt> <artifact_id>` with the artifact zip on
stdin; a Game `deploy` that would build on the host is refused. Interface with
Oteryn-Game CI: artifact `oteryn-game-image-<sha>` holding exactly `image.tar`
(`docker save` of the single tag `oteryn-game:<sha>-arm64`), uploaded by the same
qualified `oracle-operations.yml` run that streams the raw artifact zip. The host
writes at most 1 GiB of stream (3 GiB unpacked) to a 0600 file under
`state/actions`, compares its sha256 with the public artifact `digest`, and
requires the artifact id, name, `expired == false`, `workflow_run.id` and
`workflow_run.head_sha` to match. The archive's `manifest.json` must name only
that tag before `docker load`; the loaded image must be arm64 with
`org.opencontainers.image.revision == <sha>`. The transfer files are removed in
every outcome. Then the existing Game steps run unchanged: re-qualification of the
exact main head (a Game merge during the window aborts the deploy), backup,
journal, stop, migrate, image swap and supervisor start.

### Live Portal host layout and preflight

- Layout it expects: `/opt/oteryn-portal/compose.yml` (project `oteryn-portal`,
  services `portal-pg`, `portal`, `portal-worker`, `portal-gateway`, external
  network `oteryn-oracle_private`) with exactly two `image: oteryn-portal:<tag>`
  lines (the `x-portal` anchor and `portal-gateway`), and `gateway.env` with at
  most one `GATEWAY_VERSION=` line. Anything else is refused before any effect.
  The manual checkout under `src/` is never used.
- Image: the attested CI build of `deploy/oracle/portal.Dockerfile`, tagged
  `oteryn-portal:<sha8>-arm64` and labelled with the full revision. The
  recipe keeps the live runtime: Ubuntu 26.04, uid 10001, `/app/oteryn-portal`,
  `/app/static`, `/app/migrations`. It must be arm64 and pass
  `check-image` with networking disabled. The qualified source under
  `/opt/oteryn-build` only supplies the list of migrations.
- Preflight: the running release must already pass the container and
  `/readyz` checks below, so a host the probe cannot reach is refused before
  any effect instead of rolling back a good release after migration.
- Signup staging for the first release that enforces explicit approval.
  Build or load the reviewed candidate image before staging. As host root,
  use that image with the live portal service configuration. Select an active, email-verified staff account with
  `admin.access` and `cms.pages.manage`. The CLI records that account as the
  audit actor. Browser MFA cannot apply to a host-root CLI. Prepare the four
  approved UTF-8 Markdown files with real operator details, and choose new
  versions. Pause predecessor signup during publication if it still submits
  the old versions. Substitute the actual image tag, account UUID, date,
  versions and file paths in this sequence. Each Markdown file is redirected into
  the candidate container, so it can stay readable only by host root.

  ```sh
  (
    set -eu
    export CANDIDATE_IMAGE='oteryn-portal:<sha8>-arm64'
    actor='<staff-account-uuid>'
    effective='<YYYY-MM-DD>'
    terms_version='<new-terms-version>'
    privacy_version='<new-privacy-version>'
    candidate_compose=$(mktemp)
    trap 'rm -f -- "$candidate_compose"' EXIT
    cat > "$candidate_compose" <<'YAML'
  services:
    portal:
      image: ${CANDIDATE_IMAGE:?set the reviewed candidate image tag}
  YAML

    publish_edition() {
      docker compose -p oteryn-portal -f /opt/oteryn-portal/compose.yml \
        -f "$candidate_compose" run --rm -T --no-deps -e OTERYN_ENV=production \
        portal publish-legal-edition --actor "$actor" --slug "$1" --locale "$2" \
        --title "$3" --body-file /dev/stdin --version "$4" \
        --effective "$effective" --reason "${LEGAL_PUBLISH_REASON:?set the editorial reason}" --final-approved < "$5"
    }
    publish_edition terms-of-service en 'Terms of Service' "$terms_version" /root/legal/terms.en.md
    publish_edition terms-of-service pl 'Regulamin Oteryn' "$terms_version" /root/legal/terms.pl.md
    publish_edition privacy-policy en 'Privacy Policy' "$privacy_version" /root/legal/privacy.en.md
    publish_edition privacy-policy pl 'Polityka prywatności' "$privacy_version" /root/legal/privacy.pl.md
  )
  ```

  After all four commands succeed, set these entries in the live portal's
  Compose environment to the exact versions used above.

  ```dotenv
  OTERYN_TERMS_VERSION=<new-terms-version>
  OTERYN_PRIVACY_VERSION=<new-privacy-version>
  ```

  Then dispatch Oracle Operations with the candidate's full protected-main
  source SHA.

  ```sh
  candidate_sha='<full-protected-main-source-sha>'
  gh workflow run oracle-operations.yml --repo Oteryn/Oteryn-Platform --ref main \
    -f action=deploy -f source_sha="$candidate_sha"
  ```

  The host helper runs `portal check-signup-legal` against that configuration
  before backup, migration or service replacement, and again after migration
  before service replacement.

### Production Portal maintenance window

Until final production the owner allows Portal deploys at any time (decision
2026-12-01). While `/opt/oteryn-oracle/maintenance-anytime` exists (root-owned,
empty) the helper does not wait for the window below; the backup, maintenance
page and rollback still run. Remove the file to restore the scheduled window.

The owner selected **04:00 Europe/Warsaw** for production Portal deploys on
2026-11-29. Install the reviewed helpers and matching systemd units as root on
Oracle. Install the updated Caddyfile in the edge Compose directory before
enabling the timer. If installation replaces the bind-mounted file's inode,
recreate the edge container so it mounts the new file. Confirm the running
edge uses these routes and that its loopback Caddy admin API is available.

```sh
install -o root -g root -m 0755 deploy/oracle/actions-deploy.py /opt/oteryn-oracle/
install -o root -g root -m 0644 deploy/oracle/maintenance.py /opt/oteryn-oracle/
install -o root -g root -m 0644 deploy/oracle/portal_assets.py /opt/oteryn-oracle/
install -o root -g root -m 0644 deploy/oracle/maintenance.service /etc/systemd/system/oteryn-portal-maintenance.service
install -o root -g root -m 0644 deploy/oracle/maintenance.timer /etc/systemd/system/oteryn-portal-maintenance.timer
systemctl daemon-reload
systemctl enable --now oteryn-portal-maintenance.timer
systemctl list-timers oteryn-portal-maintenance.timer
```

The timer opens the host window at 04:00 local time, including DST changes.
A missed tick is skipped. The timer signals the window and leaves release
selection and approval to the operator. Schedule the existing manual
`Oracle Operations` dispatch and obtain its environment approval ahead of the
window. Confirm beforehand that the image of the commit is ready, so the candidate
finishes transfer and preflight between 03:15 and 04:05 Warsaw time. A candidate
that arrives early within that interval waits for the timer. The host
reauthorizes the exact protected-main commit and active job before taking
traffic offline and again before migration. If the transfer or approval misses
the window, dispatch a fresh run for a subsequent window.

Before the first production rollout, rehearse the whole sequence on an
isolated replica of the retained layout and time the backup, migration and
restore on representative data. Verify these host prerequisites.

- The standard edge container is `oteryn-oracle-edge-edge-1` with a writable,
  persistent `/config` volume. The marker inside that volume provides a
  bilingual 503 with `Retry-After: 300` and `Cache-Control: no-store` on the
  public Portal, www, gateway, login and API hosts. Tunnel origin restrictions
  and the native gameplay TCP relay continue to apply.
- `portal-pg` is a dedicated Portal primary, with `PGDATA` a real
  subdirectory of a single retained volume (for example
  `/var/lib/postgresql/18/docker` on PostgreSQL 18). Its parent directory must
  be writable by the container's `postgres` OS user. The cluster uses no
  symlinks, custom tablespaces or separate WAL mount. Configure the WAL
  archive and verify its spool before the deployment. During rollback
  the edge stays in maintenance until PostgreSQL promotes at the backup
  cut and confirms archival of the new timeline history and first WAL
  segment. The image provides
  `pg_basebackup`, `pg_verifybackup`, `psql`, `tar` and GNU coreutils.
  The configured `POSTGRES_USER` must be able to connect and take physical
  replication backups over the local socket as OS user `postgres`. The same
  role must be able to switch WAL and inspect archive status files.
  Use a local HBA rule for this purpose with peer authentication and an
  ident map if the names differ. Allow space for a second database directory
  under the volume, the private archive under `state/actions` and the
  compressed deploy base in the Platform off-site spool.
- The Portal and database containers need a restart policy that honors an
  explicit stop across Docker daemon restarts, such as `unless-stopped`.
  Suspend maintenance-time access through direct internal ingress and any
  independent database writer. Keep externally visible effects fenced until
  the edge reopens, including outbound integrations a starting worker could
  consume. The restore point rewinds PostgreSQL. Any effects already accepted
  by SMTP, payment providers or Game require their own reconciliation.

The runner writes a private pending journal and saves the live Compose and
gateway files before setting the edge marker. It stops and verifies serve,
worker and gateway before taking a physical base backup with streamed WAL.
It verifies the PostgreSQL manifest and WAL with `pg_verifybackup`, then
fsyncs and publishes `state/actions/<sha>-platform.base.tar` (0600).
Backup and migration each have a five-minute execution budget. The migration
runs without Compose dependencies under the reserved container name
`oteryn-portal-maintenance-migrate`. The host uses `curl` for private HTTP
probes. Candidate serve must pass container checks, the Portal schema and core
relation probe, private `/readyz`, both signup locales, and HTTP GETs for the
required stylesheets and browser scripts. Receipt retries repeat these probes
against the running release. Gateway must pass
private HTTP `/health` and the configured issuer dependency check when native
Gateway login is enabled.
These checks run before the worker starts. The final gate repeats them and
requires all four containers running, the three application roles on the exact
image, and a completed worker cycle newer than its Docker start time and less
than 60 seconds old. The progress check assumes one worker and synchronized
Oracle/PostgreSQL clocks. Each readiness phase requires two passing samples with
stable container IDs, start times and restart counts under one 60-second
deadline. For cutover, the runner checks the exact GitHub gate and workflow,
reads protected main last, then samples the same running roles again under the
same deadline. Public `/healthz` and Gateway `/health` report liveness. The
runner records activation intent, removes the marker and records the ready
release and receipt.

#### Display-name reconciliation

Install the reviewed host helper before deploying the display-name cutover.
The `portal migrate` one-off and the local `portal-pg` restore-point
connection must target the same Portal database. If migration exits and leaves
a frozen display-name snapshot, the operation reports
`oracle_operation_failed=DisplayNameReconciliationRequired` and records
`reconciling_display_names`. The maintenance page stays on, the application
roles stay stopped, and the original backup remains available for rollback.

Hold `state/actions/deployment.lock` exclusively while recording decisions
with the schema-owner connection. Follow the
[Portal reconciliation instructions](../../portal-rs/README.md#display-name-cutover-on-an-existing-database).
Release the lock and dispatch a fresh approved Oracle Operations deployment
for the **same full protected-main SHA** during an authorized maintenance
window. The helper verifies the retained release and frozen snapshot, reruns
migration, and applies the normal signup and readiness checks before activation.

If a run was interrupted in `migrating`, check the migration container and
database while holding the deployment lock. Use the same retry procedure after
the container is gone and the frozen snapshot is confirmed. If the migration
outcome is unclear, keep maintenance enabled and establish the container and
database state before taking recovery action.

#### Rollback and interrupted releases

On a confirmed migration failure without a frozen snapshot, or on a
subsequent start or readiness failure, the runner removes any remaining
migration container and stops application roles again. It stops PostgreSQL,
extracts and verifies the archive, swaps in the verified data directory and
waits for the restored primary. Only then does it restore the saved Compose
files and start the predecessor. Rollback verifies its retained image,
private `/readyz`, and the required static URLs under the same deadline using
HTTP probes that work with releases that predate the readiness CLI. An earlier failure before
migration can restart the predecessor using its existing database. A restore
or predecessor readiness failure leaves the edge in maintenance. Keep the
archive and the displaced directory (`.portal-displaced.*` beside `PGDATA`)
under operator custody until reconciliation and retention are approved.

A failed or interrupted run retains `state/actions/platform-pending.json` and
blocks another deployment except for the same-release retry above. Read it
alongside the private failure log, the
edge marker, live container state and saved configuration **while holding
`state/actions/deployment.lock` exclusively**. Before `activating`, keep the
edge closed and stop all Portal roles and any leftover migration container
when rolling back. If `restore_required=true`, restore the recorded archive
to the recorded PostgreSQL container and verify the resulting primary before
starting the predecessor. Restoring the archive also rewinds display-name
decisions recorded after the backup. If interrupted during the data-directory
swap, inspect `.portal-restore.*` and `.portal-displaced.*` while PostgreSQL is
stopped. Use the recorded verified backup to resolve any ambiguous state.
For `activating`, check whether the original edge marker continuously fenced
traffic. If it did and the maintenance-time writer fences held, keep maintenance
enabled and follow the restore procedure above. Clear maintenance only after
verifying the restored predecessor. Archive the pending journal before retrying
through a newly authorized deployment. If the marker was removed or the traffic
history is uncertain, preserve the candidate database and reconcile forward.
For either forward reconciliation or a `ready` journal, check what Caddy served
and verify the running release and probes before finishing the current record
and receipt. If traffic is still fenced and prior admission cannot be proven,
keep the fence in place pending operator reconciliation of the candidate's
current eligibility.
Before the first runner-managed release, `status` has no current record to
compare with.

To rehearse backup and restore with PostgreSQL 18.6 on an isolated Docker
daemon, run `python3 deploy/oracle/test_maintenance.py`. This starts disposable
containers and runs the same backup and restore routines the host uses.

### Independent monitoring and Discord paging

Run `monitoring.compose.yml` on a separate Linux Docker host with a separate
failure domain and outbound HTTPS and SMTP probe access. The observer runs
Prometheus, Blackbox Exporter, Alertmanager, the Discord receiver and a
provisioned Grafana dashboard. Their listeners are loopback-only. Use local
access or a separate authorized SSH forward to reach Grafana on port 13000.
The public portal and SMTP TLS probes run from the observer. The worker probe
and authenticated metrics scrape use the private Oracle SSH forward. SMTP
probes negotiate TLS without sending mail. Prometheus pages on failed or absent
signals and can report a full Oracle outage while the observer remains up.

1. Install the updated edge config and Compose file on Oracle. The edge
   publishes the monitoring listener only as `127.0.0.1:19080`. It proxies
   `/metrics` and `/release/worker`. Public ingress answers 404 for both.
   Supply a random scrape token as `OTERYN_METRICS_TOKEN` in the existing
   owner-protected Portal serve environment and restart that role. On the
   observer, place the same token in
   `/etc/oteryn/monitoring/metrics-token`, mode 0400, owned by UID 65534.
   Keep the token out of shell history, command arguments and logs.
2. Install node_exporter on the Oracle host under its own unprivileged service
   account with `--web.listen-address=127.0.0.1:19100` and the filesystem
   collector enabled. Grant the dedicated SSH identity local forwarding only
   to the edge and exporter. Use `MaxSessions 0`, `AllowTcpForwarding local` and
   `PermitOpen 127.0.0.1:19080 127.0.0.1:19100` in the account's `Match User` block and
   disable agent, X11 and remote forwarding for that identity. Pin Oracle's
   verified host key in an owner-managed known-hosts file. On the observer
   install `monitoring/oracle-monitor-tunnel.service`, create its dedicated
   `oteryn-monitor` account, and configure
   `/etc/oteryn/monitoring/oracle-ssh.conf` for that account.

   ```sshconfig
   Host oracle-monitor
       HostName <Oracle SSH host>
       User <dedicated Oracle monitor user>
       IdentityFile /etc/oteryn/monitoring/oracle-ssh-key
       UserKnownHostsFile /etc/oteryn/monitoring/oracle-known-hosts
       BatchMode yes
       IdentitiesOnly yes
       StrictHostKeyChecking yes
       ExitOnForwardFailure yes
       ServerAliveInterval 15
       ServerAliveCountMax 2
       LocalForward 127.0.0.1:19080 127.0.0.1:19080
       LocalForward 127.0.0.1:19100 127.0.0.1:19100
   ```

3. Put `[{"targets":["127.0.0.1:19100"]}]` in
   `/etc/oteryn/monitoring/targets/oracle-disk.json` on the observer. Also put
   the configured submission service in
   `/etc/oteryn/monitoring/targets/smtp.json`. For implicit TLS, use the
   `smtp_implicit` module and the matching port. Use a DNS name that matches
   the provider certificate.

   ```json
   [{"targets":["smtp.example.invalid:587"],"labels":{"module":"smtp_starttls"}}]
   ```

4. The owner creates a webhook in the intended Discord channel under
   **Edit Channel → Integrations → Webhooks → New Webhook**. Copy the webhook
   URL directly into `/etc/oteryn/alerts/discord-webhook-url` on the observer
   using a secure editor. The file must be regular, mode 0400 or 0600, owned
   by UID 65534. Set `OTERYN_DISCORD_WEBHOOK_FILE` to use a different host
   path. Create the Grafana admin password file at
   `/etc/oteryn/monitoring/grafana-admin-password`, mode 0400, owned by UID
   472. These files are mounted read-only. After replacing a file, recreate
   the affected service so the bind mount follows the replacement.
5. Start the tunnel and run
   `docker compose -f deploy/oracle/monitoring.compose.yml up -d` on the
   observer. Check that Prometheus sees the three HTTP probes and both private
   scrapes, and open **Oteryn Portal operations** in Grafana. Alertmanager
   groups by severity, waits 30 seconds to group new alerts, and batches
   updates per severity at five-minute intervals. Unchanged firing groups
   repeat after four hours. Recovery messages use the same route. Discord
   receives the alert status, severity, service and fixed rule summary.
   The local receiver logs delivery failures without the URL or response
   body. Inspect it with
   `docker compose -f deploy/oracle/monitoring.compose.yml logs discord`.

Before activation, run `python3 deploy/oracle/monitoring/test_monitoring.py`
with PyYAML installed and the pinned Prometheus and `promtool` version from the
observer Compose file, plus `alertmanager`, `amtool`,
`blackbox_exporter`, `caddy` and `openssl` on PATH. In the disposable observer drill,
confirm firing and recovery, suppression of duplicate notifications,
missing database and SMTP signals, and paging after the test origin is
stopped. On the installed observer, confirm the owner receives a controlled
test notification in the intended Discord channel.

`PortalAdminAgentLost` fires per agent when contact age reaches
`PORTAL_ADMIN_CONTROL_AGENT_LOST_AFTER_SECONDS` (default 30 seconds) or is
negative. `PortalAdminControlAgentLost` covers lost agents omitted from the
bounded per-agent metrics, even when the same scrape also reports fresh and
stale agents. For older exporters, the aggregate count is used when the
target exports only the aggregate signal.

### Rust application deployment

After a successful release applies a migration, retain every applied migration
file in an application rollback image, including the Web Push retry migration
and its additive columns. SQLx validates the embedded migration history at
startup. A post-release revert that removes an applied version fails this
check. The deployment transaction's backup restore is the recovery path for a
failed in-progress deployment.

The retained `/opt/oteryn-oracle` composition below (`public-platform.compose.yml`)
is no longer what `actions-deploy.py` deploys; see the section above. It builds
`portal-rs/Dockerfile` with `portal-rs` as context. One immutable image runs `serve`, `worker`, `migrate`
and `gateway` via `public-platform.compose.yml`. Caddy forwards directly to the
portal on port 8080, preserving the native ticket path alias to the Rust API. Rust internal mTLS is configured
on the portal using its existing `OTERYN_INTERNAL_*` settings and certificate files;
the retired nginx listener is not part of application deployment. The gateway
shares the portal network namespace to reach the Rust issuer on loopback port
8091; Caddy reaches gateway HTTP at `platform:8081`, separately from portal HTTP.
The admission and protocol flags retain their existing default-off behavior. The retained
nginx repair helper supports an opaque TCP relay for separately retained ingress
installations with nginx's stream module. It never terminates TLS or manufactures
certificate identity; the Rust listener uses `OTERYN_INTERNAL_TLS_BIND` on port
8443 in that topology. New application deployment uses direct Rust mTLS instead.

Provision the external `oteryn-oracle_private` network and PostgreSQL separately.
Supply root-owned mode-0600 `/opt/oteryn-oracle/platform.env` with the Rust
`OTERYN_DATABASE_URL` for the application role, and `platform-migrate.env` with the
schema-owner URL. Mount certificate/key files, `gateway-token` and its hexadecimal SHA-256 digest
`gateway-token.sha256` in the
read-only `platform-secrets` directory, readable by image UID 65532. These files
remain host-private; `prepare-platform.sh <reviewed-checkout>` validates their
presence and runs the Rust migration role. Before stopping services, it runs
`check-image` with the candidate web service's effective Compose user,
environment and mounts. The one-off check disables networking so the serving
container can keep its fixed address. It then checks the application database
and signup configuration.
An existing schema requires approved editions in both locales as described
above. An empty schema can proceed with first-time provisioning. Existing game/money flags remain off
unless the operator explicitly enables them.

Both Platform deployment paths provision
`/opt/oteryn-oracle/native-evidence-witness` with owner UID/GID 65532 and mode 0700.
Only the portal service mounts it read-write. Its
`GAME_AUTH_NATIVE_EVIDENCE_HIGH_WATER_DIRECTORY` points to `/var/lib/oteryn/witness`.
Retain the directory across container recreation. If the database already records
witness provenance, move the matching marker and floors from the retained store
before recreating the service. `GAME_AUTH_NATIVE_EVIDENCE_ENABLED` defaults to
off. On the public production deployment, Platform reserves Protocol 3 and the
sandbox coin checkout for testing/preproduction.

The release receipt records the latest embedded Rust migration version and
accepts only predecessors present in the candidate migration inventory. A legacy
Laravel schema receipt requires explicit operator reconciliation: the removed
application is not a migration source. Before stopping Rust writers, deployment
streams a PostgreSQL custom-format dump to a private per-attempt file, fsyncs it
and validates its archive table of contents before publishing the SHA-named dump.
Failed attempts leave the final path untouched. The backup uses the retained
PostgreSQL image as a one-off client with the migration role's exact database URL,
TLS configuration and read-only certificates. The client shell expands the URL
inside the container, keeping it out of host-side Docker arguments and logs.
Failure prevents disruption. No automatic schema rollback is attempted.

After a successful release applies `20261207205000_t79_push_retries.sql`,
roll back T79 delivery with a new application commit that restores the prior
worker behavior and retains this migration unchanged. Keep the retry columns and
the SQLx ledger entry in the deployed database. SQLx validates the applied
migration against the candidate image before startup, so an application revert
that removes the migration file fails validation. This procedure applies after
release. The deployment runner's in-progress failure recovery still uses its
pre-deploy backup.

Caddy forwards its already-resolved `{client_ip}` as a single `X-Forwarded-For`
value. Its strict trust policy accepts forwarding only from cloudflared at
`172.18.0.20` and rejects spoofed forwarding from other peers, while Rust trusts
only the Caddy container at `172.18.0.10`; the tunnel hop cannot accidentally
become the registration budget key.

Registration requires mail delivery in both `serve` and `worker`. Supply
`OTERYN_SMTP_HOST`, `OTERYN_SMTP_USERNAME`, `OTERYN_SMTP_PASSWORD`, and
`OTERYN_MAIL_FROM` in the private `platform.env`. Both roles receive
`OTERYN_PUBLIC_ORIGIN=https://oteryn.com` from the compose configuration; this
also supplies the origin used by password reset, email change, referrals and
Bazaar workers when their existing flags are enabled. `OTERYN_SMTP_TLS_MODE`
(default `starttls`) and `OTERYN_SMTP_PORT` may select the authenticated TLS
transport. The worker refuses startup when registration delivery is incomplete
(some mail settings present, others missing or invalid); with no mail settings at
all it starts and keeps verification jobs queued as a disabled consumer. In both
cases serve refuses registration POSTs with 503 until restarted with valid delivery
configuration. Existing queued verification jobs remain untouched during that
configuration failure. Configure enabled reset/email-change/referral/Bazaar
consumers' additional settings before starting the worker. With email change
enabled, `prepare-platform.sh` also requires an explicit `OTERYN_SMTP_FROM` in
the effective worker configuration before stopping services.

The gateway also trusts only Caddy at `172.18.0.10`, and receives the same single
resolved client address header. Native login/recovery and browser account/source
budgets therefore keep independent client identities behind the edge.

## Legacy account mail erasure

Account disposal defers while any matching mail job has a live lease. The
retention worker retries the closure after delivery finishes or the lease
expires. Account-exists mail participates in the same disposal transaction.
For a closure already disposed by the old routine, an authorized database
operator can call `platform_dispose_account(closure_id)` to purge residual
mail without changing its original disposal receipt. If a lease is active,
the operator can retry the call after the lease ends.

For closures finalized before address digests were captured, an authorized
database operator can use `platform_erase_legacy_invitations(closure_id,
referral_ids, staff_ids)` after the ordinary 30-day eligibility period, including
after disposal. Verify each invitation's attribution using trusted closure
evidence. Bind the closure UUID and the two UUID arrays as parameters and pass
an empty array for an unused invitation type. The transaction removes only the
selected pre-finalization invitations and their referral attempts. It returns
the count of removed invitations, and replay returns zero. When surviving
records cannot establish a reliable match, return the case to Identity and
Privacy for disposition.

## Staging

Oracle staging runs from a root shell on the host. It accepts the current
full SHA of a `codex/*` or `staging/*` branch in
`Oteryn/Oteryn-Platform`. Install these files from the same reviewed
revision once, then use the installed copies for every branch build.

```sh
install -d -m 0700 /opt/oteryn-staging
install -m 0755 deploy/oracle/staging-deploy.py /opt/oteryn-staging/
install -m 0644 deploy/oracle/staging.Dockerfile deploy/oracle/staging.compose.yml /opt/oteryn-staging/
install -m 0644 deploy/oracle/portal_assets.py /opt/oteryn-staging/
```

The host needs Python 3.11+, Git, OpenSSL, Docker Engine 28+ with BuildKit and
Compose v2, at least four CPUs and 10 GiB RAM. The largest running staging
workload, including the stack and browser qualification, is capped at 2.45 CPUs
(2.55 with the optional tunnel) and under 6 GiB RAM. Cargo builds use two jobs
and staging-specific cache IDs.
The CLI refuses a held production deployment lock or a pending production
deployment when it starts, before building, and before replacing staging.
Each check releases its shared read lock immediately.
The deploy worker checks the remote branch heads again after configuration
preparation and any Cloudflared pull, immediately before taking down the
serving stack. At the same point it checks that the image tag still names the
image this deploy built, using the image ID and recipe digest in
`run/<sha>/runtime-image.json`. A refusal preserves the serving stack and its
configuration.

```sh
python3 /opt/oteryn-staging/staging-deploy.py deploy <full-sha> --deploy-only
python3 /opt/oteryn-staging/staging-deploy.py deploy <full-sha> --full-suite
python3 /opt/oteryn-staging/staging-deploy.py deploy <full-sha> specs/legal-pages.spec.mjs
python3 /opt/oteryn-staging/staging-deploy.py deploy <full-sha> specs/legal-pages.spec.mjs --pg-tests oteryn-db,oteryn-web
python3 /opt/oteryn-staging/staging-deploy.py status
python3 /opt/oteryn-staging/staging-deploy.py logs
python3 /opt/oteryn-staging/staging-deploy.py status <full-sha>
python3 /opt/oteryn-staging/staging-deploy.py logs <full-sha>
python3 /opt/oteryn-staging/staging-deploy.py status <full-sha>.<attempt>
python3 /opt/oteryn-staging/staging-deploy.py logs <full-sha>.<attempt>
```

A bare `deploy <full-sha>` or `--full-suite` runs the full `pl-1440` Playwright
project. Use `--deploy-only` to deploy without test suites. It still qualifies
static files with both web services' Compose configuration before replacing the
stack and probes the served assets before starting the optional tunnel.
`--pg-tests` requires
full-suite or single-spec qualification and runs the requested crates after
Playwright.

A successful launch returns as soon as the deploy is queued. `status` shows the
serving SHA and live readiness alongside the deploy phase and summary. Bare
`status` returns 2 while either staging lock is held and reports the active
qualification when it runs on its own, even after a newer deploy-only run.
`logs` prints the latest deploy's phase history and summary. Pass a SHA to
either command to read that run's receipt. Receipt exit codes are 0 for passed,
1 for failed or interrupted, and 2 for pending or unavailable.
`status <sha>` and `status <sha>.<attempt>` also require the requested SHA to
be current and ready before returning 0. They return 1 if a passed run fails
that live check and still print the recorded phase and summary.
Live readiness checks the loopback portal, the current worker incarnation and,
when the stack was deployed with a tunnel, a live Cloudflare connector probe. A
lost connector fails readiness even if the loopback origin still responds.
While a replacement runs, `status` reports no current SHA; the new SHA becomes
current only once its stack and tunnel are ready.
The detailed state is under `/opt/oteryn-staging/run/<sha>/`.
Keep the generated environment files and captured mail private.

Unless [`host.json`](#test-host) keeps the database, each replacement recreates
PostgreSQL, migrates it, installs the testing legal
pages, seeds test accounts through the portal CLI and loads the sample data
from the deployed SHA, unless the host file asks for
[real data](#real-data-instead-of-sample-data). This uses the updated host deploy script, Compose file
and staging Dockerfile together. Candidate branches need the staging seed CLI,
the sample SQL and the atlas files. The staging portal is reachable on
`127.0.0.1:18080` on the host, including `/readyz`. Port 18080 is served by
`portal-public`, a second `serve` on the
same database whose origin comes from `/opt/oteryn-staging/public-origin`
(one `https://<hostname>` line; without the file it is the loopback origin).
Put the public HTTPS hostname there so CSRF, passkeys and mail links match
the address people use. The staff panel runs only on its own
host, named in `/opt/oteryn-staging/admin-origin` (one `https://<hostname>`
line, different from `public-origin`).
Cookies are host-only, so staff sign in there separately from the player
portal; without the file the staff panel stays off. Passkeys are bound to the
public host, so staff use TOTP on the staff host. Mail goes to the stack's authenticated
STARTTLS catcher. Paid services use the portal's built-in dummy payment
provider; no payment provider account or money is involved. No Game server is
connected unless the host file below names one.

### Optional character services and game login

The standard staging stack can opt into character services, desktop game login
and Store purchase through the root-owned `character-services.env` host file. The staging
helper regenerates the service configuration on each deploy and publishes any
configured Game listener ports to host loopback. Configure desktop access at
the staging edge. [Host file, allowlist and networking](CHARACTER_SERVICES.md)
A test host can also connect the staff panel to the Game's admin agent:
[admin control](ADMIN_CONTROL.md).

### Retained staging fixtures

Install and enable the host timer alongside the three staging files above.
Start the service once to refresh an existing stack as soon as the files are installed.

```sh
install -o root -g root -m 0644 deploy/oracle/oteryn-staging-fixtures.{service,timer} /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now oteryn-staging-fixtures.timer
systemctl start oteryn-staging-fixtures.service
```

The daily job uses the current deployment and takes the staging deployment
lock. It renews the offline password ranges when they have at most seven days
left or are incomplete, preserving the registration settings and the sample
password refusals. It rotates the seven-day SMTP certificate and its CA after
five days, preserving the SMTP credential. The rotation briefly restarts
Mailpit and the three Portal processes that use its CA. Mailpit's temporary
inbox clears on restart. The staging database and deployment SHA are retained.
If a deploy holds the lock or a refresh fails, the timer retries at its next
daily run. Check failures with `journalctl -u oteryn-staging-fixtures.service`.

### Optional staging Cloudflare Tunnel

1. Create a remotely managed tunnel for staging in Cloudflare Zero Trust. Set
   `public-origin` to the HTTPS hostname you will publish. If using a staff
   hostname, set `admin-origin` as well.
2. Store the connector token in `/opt/oteryn-staging/tunnel-token` as a nonempty
   regular file owned by `root:root` with mode `0600`. Use your secret manager
   or a private root-only editor to populate the file. The deploy helper checks
   the metadata, then mounts the file read-only into the connector.
3. Publish each staging hostname in the tunnel dashboard with service
   `http://portal-public:8080`, preserving the public Host header. Set up the
   proxied DNS route to that tunnel and keep the staging Cloudflare Access
   policies on the published hostnames. If browser tests need the staging mail
   view, add a higher-priority path rule `/__mailpit/.*` to
   `http://ingress:8080` under Access. Keep Cloudflare's original visitor IP
   header enabled and leave Pseudo IPv4's overwrite mode off.
4. Run the normal staging deploy. It waits for the connector to register
   a connection with Cloudflare. Check `/readyz` locally and through the
   Access-protected hostname. The helper starts the optional service and selects
   `OTERYN_TRUSTED_PROXY_MODE=cloudflare-tunnel` for `portal-public` together.
   Its `OTERYN_TRUSTED_TUNNEL_PEER=172.31.254.2` matches the connector's
   address on the isolated Docker network.

Without the token file, the deploy uses the loopback ingress on port 18080
and the existing `X-Forwarded-For` mode. Caddy continues using the forwarded
mode for its Oracle routes. To roll back staging, switch the DNS route back
to your fallback and remove the staging token file before redeploying.

### Staging test accounts

Use `<name>@staging.invalid` on the player portal or, for staff, on the
configured staff host. The deploy creates
`/opt/oteryn-staging/test-accounts.json` once as `root:root` with mode `0600`.
It contains the passwords and, where applicable, the Base32 TOTP secrets
(SHA-1, six digits, 30 seconds). The next deploy reuses the file and restores
the original login setup in the fresh database.

| Account | What it tests |
| --- | --- |
| `player-basic` | Verified password login, two characters and a party post |
| `player-mfa` | Verified player with TOTP and a boss party post |
| `player-premium` | Active 30-day premium grant, without a purchase |
| `player-guild-leader` | Two characters, including Galen Ashbrook, leader of Lantern Watch |
| `player-new` | Account with unverified email |
| `player-restricted` | Active restriction, including blocked party creation |
| `founder`, `staff-platform-admin` | Platform administrator with TOTP |
| `staff-security-admin` | Account roles and audit access with TOTP |
| `staff-content-editor` | Content editing and publishing with TOTP |
| `staff-moderator` | Moderation with TOTP |
| `staff-support` | Tickets and reports with TOTP |
| `staff-operations` | Portal settings and game catalogue administration with TOTP |
| `staff-game-admin` | Game administration role with TOTP |
| `staff-game-analyst` | Game analytics role with TOTP |
| `staff-game-dba` | Game database operations role with TOTP |
| `staff-game-master-senior` | Senior game master role with TOTP |
| `staff-game-operator` | Game operations role with TOTP |
| `staff-game-release` | Game release role with TOTP |
| `staff-game-security` | Game security role with TOTP |
| `staff-game-support` | Game support role with TOTP |
| `staff-game-viewer` | Read-only game staff role with TOTP |

Sample data covers Ashen Coast, Silverfen and Cinderpeak, with 50 named
characters, highscores, growth and daily statistics, guilds, deaths, houses,
party listings, wiki entries, daily boosts, an atlas tile and league standings.
Collection shows two sample cards to signed-in, verified players. To try the
compare form, paste the character IDs
`019a0000-0000-7002-8000-000000000001,019a0000-0000-7002-8000-000000000002`.
The sample feed refreshes short-lived read-model watermarks while staging is up.
World registry status remains unknown without a Game server.
None of this is loaded with `"sample_data": false`.

Deploy-only runs build the serving image and finish once staging is ready.
For qualification, the installed launcher builds the browser image and checks
that its Playwright config reports clean ledger provenance for the selected SHA
before it replaces the serving stack. A candidate that only reads Git metadata
cannot qualify in this image, which ships no Git checkout. Deploy-only can still
serve that candidate. Candidates with the compiled revision command can also
qualify with earlier installed Dockerfiles that lack the ledger revision file.
Qualification releases the deployment lock after readiness and uses its own
lock and Compose project so another branch can reach staging while tests run.
Each launch prints a receipt containing the SHA and a 32-character hexadecimal
attempt ID. Pass the receipt to `status` or `logs` to read that attempt's
result after a same-SHA retry. Direct host commands with just a SHA show the
latest attempt for that SHA. The summary stays with the receipt until the SHA
ages out of retention. A missing exact receipt returns exit code 3.

After a worker exits unexpectedly, `status` and `logs` record a terminal
failure with reason `interrupted`. The failure is readable by the predecessor
helper. Before rolling back the helper after an interruption, run `status` with
the installed helper to reconcile the latest attempt. The next qualification
removes abandoned browser and PostgreSQL job containers in the qualification
project before starting its tests.

Browser qualification runs the deployed revision's portal binary in a disposable
CI fixture stack via `portal-rs/e2e/local.mjs` and `run.mjs`. The browser and its
temporary PostgreSQL cluster share an isolated network namespace and never
connect to the tunnel-facing deployment. The synthetic Game producers and
payment fixture run there with throwaway keys. The launcher owns the flags,
legal pages, test CA, mail sink and seed data. The browser database also gets
the staging password-range fixture for password changes and recovery on the
offline network. A read of the sandbox admin page once a minute keeps the
shared staff fixture active during the full project. The character creation
harness runs generated scripts from the browser's private executable tmpfs.
A spec path runs just that file in `pl-1440`. The separate Portal RS E2E workflow
covers all four projects. The staging report retains counts, test names and
failure types.

### Staging from GitHub Actions

`oracle-staging.yml` deploys pushes to `staging/**` with `--deploy-only` and
waits for readiness. A manual dispatch accepts any eligible `codex/*` or
`staging/*` head and waits for `pl-1440`, limited to one spec if supplied.
The workflow runs only on the third runner service in
`runners.compose.yml`, `oteryn-oracle-staging`, registered in its own org
runner group `staging-runners` with labels `oteryn-staging` and
`oteryn-oracle-staging`. That runner volume holds one key,
`/home/runner/.ssh/oracle-staging`, and no production key; branch code never
runs on the production runners. Root's `authorized_keys` binds the key with
`restrict,command="/usr/bin/python3 /opt/oteryn-staging/staging-ssh.py"`.
The adapter accepts `status [sha[.attempt]]`, `logs [sha[.attempt]]` and
`deploy <sha> [--deploy-only | --full-suite | specs/<file>.spec.mjs] [--pg-tests a,b]`. It passes an argument
list to the installed staging CLI, and refuses a deploy while another SHA is
still pending. Install it next to the CLI:

```sh
install -m 0755 deploy/oracle/staging-ssh.py /opt/oteryn-staging/
```

The workflow polls bare `status` while either staging slot is occupied.
With the current helper and adapter installed, SSH `deploy` waits up to four
hours for the exact attempt and returns its result and logs. The workflow's
subsequent SHA-only SSH status and logs refer to the latest SSH submission
for that SHA. A direct host retry leaves that selection intact. Without an SSH
submission for the SHA, a SHA-only SSH read returns 2. The workflow
serializes submissions from its runner, and the runner SSH key is dedicated to
that workflow.
The workflow succeeds only when its final SHA-only `status` and `logs`
both return 0.

Optional PostgreSQL tests run one crate at a time in the staging builder image,
each with a fresh database and a role that cannot connect to the portal database.
The stack stays available after testing. The next deployment replaces it and
removes staging images and checkouts beyond the last three distinct attempted
SHAs, while preserving the serving checkout if a replacement never starts.

## Test host

A second host can run the same scripts as a long-lived test server: portal,
gateway, edge and Game, with sandbox payments and `OTERYN_ENV=testing`. It can be
arm64 or amd64; every image is built or loaded for the Docker host's own
architecture and an image for the other one is refused. `actions-deploy.py` and
the GitHub Actions deployments stay on the production host. Nothing in this section
starts by itself, and nothing is started without the owner's deploy decision.

| Name | Reaches | DNS | Target |
| --- | --- | --- | --- |
| `test.oteryn.com` | Portal | Tunnel | `http://172.31.254.3:8080` |
| `test-staff.oteryn.com` | Staff panel | Tunnel | `http://172.31.254.3:8080` |
| `test-api.oteryn.com` | Machine API, optional | Tunnel | `http://172.31.254.3:8080` |
| `test-game.oteryn.com` | Game | DNS only | `<host address>:443`; the edge relays to 172.18.0.11:7172 |
| `test-login.oteryn.com` | Login gateway | DNS only | `<host address>:443`; the edge passes to 172.18.0.12:8081 |
| `test-gateway.oteryn.com` | Login gateway | DNS only | `<host address>:443`; the edge passes to 172.18.0.12:8081 |

The owner supplies the tunnel rules and DNS records above, the
`-amd64` Game image and the values in `character-services.env` that come from the
Game coordinator. The scripts generate database passwords, portal keys, test
accounts, the test CA with its certificates, the gateway token and the wrapping
key. Keep the host's address out of this repository.

### Order of steps

1. Install Docker 28+ with Compose 2.30+, Python 3.11+, Git and OpenSSL. Create
   the edge network before any other Compose project can take its range. The fixed
   addresses 172.18.0.x and 172.30.84.0/24 are local to each host:

   ```sh
   docker network create --subnet 172.18.0.0/16 oteryn-oracle_private
   ```

2. Install the staging files as in [Staging](#staging), then the host settings
   below as `/opt/oteryn-staging/host.json` (`root:root`, mode 0644).
3. Write `https://test.oteryn.com` to `/opt/oteryn-staging/public-origin` and
   `https://test-staff.oteryn.com` to `/opt/oteryn-staging/admin-origin`. In the tunnel
   whose `cloudflared` runs on this host, add a rule with the target above for each
   tunnel name, before any rule without a host name. The tunnel rules of this host are
   changed in Cloudflare, not in a local configuration file. Keep the public Host header and
   the visitor IP header, leave Pseudo IPv4's overwrite mode off, and put the staff
   name behind Cloudflare Access. Do not create `tunnel-token`. The `Caddyfile` does
   not see these requests, so its path rules do not apply: `/metrics` and `/release/*`
   must be blocked in the tunnel. For each of the three names, put a rule with the path
   `^/(metrics|release)(/|$)` and the service `http_status:404` before the name's own
   rule.

   Before the deploy of step 6, check the tunnel names without signing in:

   ```sh
   for url in https://test-staff.oteryn.com/ https://test.oteryn.com/metrics \
              https://test.oteryn.com/release/worker; do
     curl -sS -o /dev/null -w '%{http_code} %{redirect_url}\n' "$url"
   done
   ```

   The first must be Cloudflare Access: a 302 to `<team>.cloudflareaccess.com`, or its
   403. On any other answer, a 502 too, remove that tunnel rule until Access covers the name.
   The other two must be 404. `/release/worker` decides whether the blocking rule works:
   `/metrics` is 404 without the token anyway. Any other answer means that the rule is
   missing; before the first deploy that is a 502. Check `test-api.oteryn.com` the same
   way when it is used.

4. Create the character-services files, from the reviewed checkout. Each Game purpose
   has its own identity:

   ```sh
   python3 deploy/oracle/prepare-test-host.py \
     --internal-name platform-internal.test.oteryn.internal \
     game-evidence.test.oteryn.internal node-1.test.oteryn.internal \
     game-ops.test.oteryn.internal game-characters.test.oteryn.internal \
     game-character-commands.test.oteryn.internal \
     game-character-services.test.oteryn.internal \
     game-store.test.oteryn.internal game-premium.test.oteryn.internal \
     game-restore.test.oteryn.internal
   ```

   It creates only what is absent, prints paths only and refuses the production host.
   Under `/opt/oteryn-staging` it writes:

   - `character-services-tls/`: `ca.crt`, `internal.crt` and `internal.key` for the
     mTLS listener, `gateway-token` with `gateway-token.sha256`, and
     `admission-wrapping.key`. Add `--native-name <name>` only if clients of the
     native HTTPS listener trust the test CA; otherwise supply a public certificate.
   - `character-services-state/custody` and `witness`, empty.
   - `character-services-ca/ca.key`, which never leaves this root-only directory.
   - `game-peers/<identity>.crt` and `.key`, one pair per Game purpose. Copy them to
     where the Game configuration reads them, together with `ca.crt`.

   Every certificate has its own key and its name as subject. Certificates last 825
   days. To renew one, move its `.crt` and `.key` away and run the same command again;
   what stays is kept.

   Peer certificates issued before this rule all have the subject `CN=Oteryn test host`,
   and Game refuses to start with them. Reissue the peers alone; the CA, the portal's
   certificate and the token stay:

   ```sh
   cd /opt/oteryn-staging
   openssl x509 -in game-peers/game-store.test.oteryn.internal.crt -noout -subject
   mv game-peers game-peers.old
   # Now the command of this step again, from the reviewed checkout. Then:
   for certificate in game-peers/*.crt; do openssl x509 -in "$certificate" -noout -subject; done
   ```

   Copy the new pairs to where the Game configuration reads them, then remove
   `game-peers.old`. The portal checks the DNS name, which stays the same, so it needs
   no restart.

   Then write `character-services.env` as described in
   [CHARACTER_SERVICES.md](CHARACTER_SERVICES.md), with the
   [values below](#identities-authorities-and-the-edge).
5. Install `Caddyfile`, `edge-test.Caddyfile`, `edge-test-redirect.Caddyfile` and
   `game-supervisor.py` in `/opt/oteryn-oracle`, with this root-owned
   `/opt/oteryn-oracle/.env`. Leave `game-runtime.compose.yml` out:
   `prepare-game.sh` installs it there with the right image, and only when absent.

   ```sh
   OTERYN_EDGE_PORTAL_HOST=test.oteryn.com
   OTERYN_EDGE_API_HOST=test-api.oteryn.com
   OTERYN_EDGE_LOGIN_HOST=test-login.oteryn.com
   OTERYN_EDGE_GATEWAY_HOST=test-gateway.oteryn.com
   OTERYN_EDGE_GAME_HOST=test-game.oteryn.com
   OTERYN_EDGE_REDIRECT_HOSTS=oteryn.com,www.oteryn.com
   OTERYN_GAME_MEMORY=5g
   OTERYN_GAME_PORTAL_LISTENER=172.18.0.12:8443
   ```

   Compose reads it for the files beside it. Without the memory line Game has no limit.
   The last line makes the [Game supervisor wait for the portal](#game-runtime-and-restart-ownership),
   for example after a reboot of the host; without it a person must then clear the marker.
   The [redirect line](#names-that-the-edge-does-not-serve) is optional.
   Give the Game supervisor the same file with a drop-in for both
   `oteryn-game.service` and `oteryn-game-certificate.service`:

   ```ini
   # /etc/systemd/system/<unit>.d/test-host.conf
   [Service]
   EnvironmentFile=/opt/oteryn-oracle/.env
   ```

   A missing drop-in leaves the supervisor on the production name, so it finds no
   certificate and does not start Game. An empty or malformed name is refused.

   Do not install `edge.compose.yml` from the repository: alone it serves the
   production names. Create the edge Compose file of this host from the reviewed
   checkout instead, and again after every change of `.env` or of the two sources:

   ```sh
   docker compose --project-directory /opt/oteryn-oracle \
     --env-file /opt/oteryn-oracle/.env \
     -f deploy/oracle/edge.compose.yml -f deploy/oracle/edge-test.compose.yml \
     config --output /opt/oteryn-oracle/edge.compose.yml
   ```

   It is the only edge Compose file there and holds the test names itself, so a plain
   restart with it cannot serve another name.
6. After the owner's deploy decision, run the staging deploy with `--deploy-only`,
   build the edge image under its test tag, start it, then prepare Game. Run these
   commands from the reviewed checkout:

   ```sh
   python3 /opt/oteryn-staging/staging-deploy.py deploy <full-sha> --deploy-only
   docker build -f deploy/oracle/edge.Dockerfile \
     -t oteryn-edge:2.11.7-l4-0.1.3-test deploy/oracle
   docker compose -f /opt/oteryn-oracle/edge.compose.yml up -d
   OTERYN_GAME_DB_MEMORY=3g OTERYN_GAME_IMAGE=oteryn-game:<40-hex sha>-amd64 \
     bash deploy/oracle/prepare-game.sh
   ```

   Set `OTERYN_GAME_DB_MEMORY` on every later run too; without it the Game database
   is recreated with no limit.

   Then install the two timers of the Game database. Both are required. Its server
   certificate is valid for 30 days and only
   `oteryn-game-db-certificate.timer` renews it; the other one makes the backups:

   ```sh
   install -m 0644 deploy/oracle/prepare-game-db.py deploy/oracle/game-backup.py /opt/oteryn-oracle/
   install -m 0644 deploy/oracle/oteryn-game-db-certificate.service \
     deploy/oracle/oteryn-game-db-certificate.timer deploy/oracle/oteryn-game-backup.service \
     deploy/oracle/oteryn-game-backup.timer /etc/systemd/system/
   systemctl daemon-reload
   systemctl start oteryn-game-db-certificate.service oteryn-game-backup.service
   systemctl enable --now oteryn-game-db-certificate.timer oteryn-game-backup.timer
   ```

   Players count as Free until `game-premium.env` exists; see
   [Game runtime and restart ownership](#game-runtime-and-restart-ownership).

   A missing or empty name stops the command of step 5; the edge refuses to start with
   a malformed or production name. Never build or tag the image without `-test` on this
   host: without it, the repository's `edge.compose.yml` cannot start here. The first
   Game start follows [Game runtime and restart ownership](#game-runtime-and-restart-ownership).
7. Check the certificates of the names that point at the host. Each must be valid for
   its name and for 14 more days:

   ```sh
   for name in test-game.oteryn.com test-login.oteryn.com test-gateway.oteryn.com; do
     if certificate=$(openssl s_client -connect <host address>:443 -servername "$name" \
          -verify_hostname "$name" -verify_return_error </dev/null 2>/dev/null) &&
        printf '%s' "$certificate" | openssl x509 -noout -checkend 1209600 >/dev/null
     then echo "ok     $name"; else echo "FAILED $name"; fi
   done
   ```

   The Game client trusts only Let's Encrypt's ISRG Root X1. Caddy asks Let's Encrypt
   alone as long as the configuration has no `email` and no other issuer, so add neither.

### Identities, authorities and the edge

These `character-services.env` values belong to the certificates of step 4. The
switches, file paths, clock bounds and the other keys follow
[CHARACTER_SERVICES.md](CHARACTER_SERVICES.md); replace the UUIDs with the test
World and channel.

| Key | Value |
| --- | --- |
| `GAME_AUTH_NATIVE_EVIDENCE_MTLS_CLIENT_IDENTITY` | `game-evidence.test.oteryn.internal` |
| `GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES` | `{"node-1.test.oteryn.internal":["<world UUID>/<channel UUID>"]}` |
| `GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_IDENTITIES` | `{"game-ops.test.oteryn.internal":["<world UUID>/<channel UUID>"]}` |
| `PORTAL_LCFA_INTERNAL_IDENTITY` | `game-characters.test.oteryn.internal` |
| `PORTAL_CHARACTER_COMMAND_IDENTITIES` | `{"game-character-commands.test.oteryn.internal":[]}` |
| `PORTAL_CHARACTER_SERVICES_IDENTITY` | `game-character-services.test.oteryn.internal` |
| `PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY` | `game-store.test.oteryn.internal` |
| `PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_MTLS_CLIENT_IDENTITY` | `game-premium.test.oteryn.internal` |
| `PORTAL_GAME_RESTORE_NOTICE_IDENTITY` | `game-restore.test.oteryn.internal` |
| `GAME_AUTH_NATIVE_EVIDENCE_SOURCE_AUTHORITY` | `platform` |
| `PRODUCTS_ENTITLEMENTS_STORE_SOURCE_AUTHORITY` | `platform` |
| `OTERYN_LCFA_SOURCE_AUTHORITY` | `oteryn-game-test-characters` |
| `OTERYN_CHARACTER_COMMAND_SOURCE_AUTHORITY` | `oteryn-game-test-commands` |
| `PORTAL_CHARACTER_COMMAND_SOURCE_AUTHORITY` | `oteryn-game-test-commands` |
| `OTERYN_CHARACTER_SERVICES_COMMAND_AUTHORITY` | `oteryn-game-test-commands` |
| `OTERYN_CHARACTER_SERVICES_PROJECTION_AUTHORITY` | `oteryn-game-test-services` |
| `PORTAL_CHARACTER_SERVICES_PROJECTION_AUTHORITY` | `oteryn-game-test-services` |
| `PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY` | `oteryn-game-test-restore` |
| `OTERYN_INTERNAL_TLS_BIND` | `0.0.0.0:8443` |
| `GATEWAY_LISTEN_ADDR` | `0.0.0.0:8081` |

`"edge": true` in `host.json` connects the staging stack to the edge and Game. Only
the relay container `character-services` joins `oteryn-oracle_private`, as
172.18.0.12, under the name `platform` and the DNS name in
`OTERYN_INTERNAL_TLS_CERT_FILE`. The portal, its database and mail stay off that
network. Then:

- The edge passes the login and gateway names to `platform:8081`.
- The Game container reaches the internal mTLS listener at
  `platform-internal.test.oteryn.internal:8443`. TLS ends in the portal; the relay
  passes bytes only.

The deploy refuses the setting before anything is stopped when the gateway login is
off or not on port 8081, the mTLS keys are missing, the certificate does not carry
exactly one lower-case DNS name with a dot, the network is absent or has another
range, or the host is the production host.

Login rate limits stay per client. The edge overwrites `X-Forwarded-For` with the
address it saw. The relay carries port 8081 only for the edge at 172.18.0.10 and closes
every other connection to it, also from Game. The gateway trusts one address, the
relay's own 172.21.255.251 on the internal network. The deploy generates the filter and
that trust together; neither is a key in a host file. With this setting port 8081 is
not published on host loopback. The three DNS-only names need only an A record;
the edge listens on IPv4.

This trusts fixed addresses on `oteryn-oracle_private`: 172.18.0.10 is the edge, and
the edge itself takes client addresses from 172.18.0.20, the connector of
`tunnel.compose.yml`. Do not start that connector here, and give neither address to
another container.

`test.oteryn.com`, `www.test.oteryn.com` and `test-api.oteryn.com` are plain HTTP
sites on this edge, so it requests no certificate for them. The tunnel goes straight
to the portal and does not use them. Do not point these names at the host in DNS.

### Names that the edge does not serve

This host also receives production names, from the production tunnel and from DNS
records. `edge-test.Caddyfile` answers 404 over HTTP to every name except the test
names, to a request without a Host header and to a bare address. On 443 a handshake
for any other name fails, and only `test-game.oteryn.com` is relayed to Game. No
certificate is requested for a production name, and the edge refuses one as a test
name.

`OTERYN_EDGE_REDIRECT_HOSTS` lists names, separated by commas, that get a temporary
redirect (302) to the portal test host over plain HTTP, with path and query. Empty or
absent turns it off. The answer is marked `no-store` and sends no HSTS header. The
edge refuses a malformed name, a repeated one and a test name.

In the production tunnel, point the rules for `oteryn.com` and `www.oteryn.com` at
`http://172.18.0.10:80`. A rule to `https://172.18.0.10:443` cannot get the redirect:
the edge has no certificate for these names, so the handshake fails and visitors see
an error from Cloudflare (502).

### The direct login name

`OTERYN_EDGE_NATIVE_HOST` in `.env`, equal to `OTERYN_EDGE_LOGIN_HOST`, relays that name
raw to the portal's own TLS listener, which remembered devices need. The gateway name is
unchanged. Set these in `character-services.env` first and deploy:

- `OTERYN_NATIVE_TLS_BIND=0.0.0.0:9444` and `OTERYN_NATIVE_TLS_HOST` with the login name,
- `OTERYN_NATIVE_TLS_CERT_FILE` and `OTERYN_NATIVE_TLS_KEY_FILE`: copies of the
  certificate that the edge holds for this name,
- `OTERYN_NATIVE_TLS_MAX_CONNECTIONS=512`, then the device settings from
  [Character services](CHARACTER_SERVICES.md).

The edge still renews the certificate, because challenges do not pass the relay. The
portal reads its copy only at start: copy the renewed files and deploy before the old one
expires. All clients of this name share one source address in the portal's request
limits. Without the line the login name serves the gateway, as before.

### A second Game node

A test host can run a second Game node, for a second channel of the same World. Both
nodes use the same Game database and the same image: `game-runtime-2.compose.yml` is an
overlay that names no image. Everything else is separate:

| | First node | Second node |
| --- | --- | --- |
| Unit | `oteryn-game.service` | `oteryn-game-2.service` |
| Certificate check | `oteryn-game-certificate.timer` | `oteryn-game-2-certificate.timer` |
| Node files | `/opt/oteryn-game` | `/opt/oteryn-game-2` |
| Operations files | `/opt/oteryn-game-ops` | `/opt/oteryn-game-ops-2` |
| Supervisor state | `state/game-controller` | `state/game-controller-2` |
| Premium settings | `game-premium.env` | `game-premium-2.env` |
| Name in `.env` | `OTERYN_EDGE_GAME_HOST` | `OTERYN_EDGE_GAME2_HOST`, no default |
| Memory limit in `.env` | `OTERYN_GAME_MEMORY`, else none | `OTERYN_GAME2_MEMORY`, else 6g |
| Addresses | 172.18.0.11, 172.30.84.11 | 172.18.0.13, 172.30.84.13 |

Inside the container the paths are the same for both, so a node file names
`/srv/oteryn/game/...` as before. Which publishers the second node may run, its holder
slot and its database access come from the Game coordinator.

1. Point the new name at the host with a DNS-only A record.
2. Repeat the certificate command of step 4 with `node-2.test.oteryn.internal` added.
   In `character-services.env`, give that name the scope of the new channel in
   `GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES`, add the same scope to
   `game-ops.test.oteryn.internal` in `GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_IDENTITIES`,
   and deploy.
3. Add `OTERYN_EDGE_GAME2_HOST=<name>` to `/opt/oteryn-oracle/.env`. Install the new
   `Caddyfile` and `edge-test.Caddyfile`, create the edge Compose file again and start
   it, as in steps 5 and 6. This restarts the edge and ends every game connection.
4. Register the channel with its own host name, without native login.
5. Install the overlay and the units. The current `game-supervisor.py` serves both
   nodes; the running one keeps the old code until its next start.

   ```sh
   install -m 0600 deploy/oracle/game-runtime-2.compose.yml /opt/oteryn-oracle/
   install -m 0700 deploy/oracle/game-supervisor.py /opt/oteryn-oracle/
   install -m 0644 deploy/oracle/oteryn-game-2.service \
     deploy/oracle/oteryn-game-2-certificate.service \
     deploy/oracle/oteryn-game-2-certificate.timer /etc/systemd/system/
   systemctl daemon-reload
   ```

6. Prepare the node files and the first assignment with the Game coordinator. The
   supervisor replaces an earlier incarnation, so it needs
   `/opt/oteryn-oracle/state/game-controller-2/migration-baseline.json` with
   `previous` (the node id of the first registration), `world_id`, `channel_id` and
   `node_identity`.
7. Start it, wait for `oracle_game_ready` in its journal, then turn on native login for
   the channel:

   ```sh
   systemctl enable --now oteryn-game-2.service oteryn-game-2-certificate.timer
   ```

For every later release stop `oteryn-game-2.service` before the first node, and start
it after the first node is ready. Both World pins and content revisions change with it.
To take the second node away, turn off native login for its channel, then disable both
units.

### The tunnel of the host

`"tunnel": "host"` in `host.json` is for a host whose own `cloudflared` process serves
the test names. It is refused on the production host and
together with the file `tunnel-token`, and it needs `public-origin` and `admin-origin`. The stack then starts no connector and waits for
none. `portal-public` has the fixed address 172.31.254.3 on the internal network
`tunnel`, with no published port. It trusts `CF-Connecting-IP` only from 172.31.254.1,
the address that this network has on the host. The setting also gives the public
portal `OTERYN_TEST_SERVER_NOTICE=true`.

By default Docker gives that network no address on the host, so a host process could
not connect. The setting changes that, and the network stays internal. Two effects
remain: every local process on the host can connect and name a client address, and
`portal-public` with its gateway can reach services that listen on all host addresses.

Only the edge publishes ports outside the host, 443 and 80. Port 80 serves the
certificate challenge and the redirects. Everything else is on 127.0.0.1 or not
published.

### Later Game releases and image builds

`actions-deploy.py` does not serve this host, so later Game releases are loaded by
hand, after the owner's deploy decision. Copy the reviewed `-amd64` image archive to
the host. Then, from the reviewed checkout:

```sh
(
set -euo pipefail
image=oteryn-game:<40-hex sha>-amd64
docker load --input image.tar
systemctl stop oteryn-game.service
systemctl start oteryn-game-backup.service
OTERYN_GAME_DB_MEMORY=3g OTERYN_GAME_IMAGE="$image" bash deploy/oracle/prepare-game.sh
runtime=/opt/oteryn-oracle/game-runtime.compose.yml
staged=$(mktemp "$runtime.XXXXXX")
trap 'rm -f "$staged"' EXIT
sed -E "s#^(    image:) oteryn-game:[^ ]+\$#\1 $image#" "$runtime" > "$staged"
test "$(grep -cxF "    image: $image" "$staged")" = 2
mv -T "$staged" "$runtime"
)
```

Stop at the first command that fails, and do not start Game yet. `prepare-game.sh`
checks the image and migrates the database; it never changes an installed runtime file.
The count must be 2, for Game and its operations tool. An old image does not undo a
migration, so the backup must succeed first.

The image brings a new World bundle, but the host's own Game configuration and the Game
database still name the old one. With Game still stopped:

1. Set the World pin in the host's Game configuration to the bundle of this image.
2. Set the content revision there to the one of this release.
3. Activate that content in the Game database with the operations tool of the new image:

   ```sh
   docker compose -f /opt/oteryn-oracle/game-runtime.compose.yml run --rm -T --no-deps \
     ops content activate <arguments of this release>
   ```

The key names, both values and the arguments come from the Game coordinator with each
release; do not take them from an earlier one. A start without all three fails and can
leave the reconciliation marker. Then start Game:

```sh
systemctl start oteryn-game.service
```

The database timers of step 6 must be installed; a database prepared before the backup
rule was generated needs it from
[Oracle Actions operations](#oracle-actions-operations). The supervisor starts the
new image as it stands: it asks for a release record only when `actions-deploy.py`
left one.

Never build a Game release image on this host while its services run. With two jobs
the build uses about 15 GB of memory. Build it elsewhere and load it, or stop the
stack first. `staging-deploy.py` does build the portal image on this host, beside the
running stack. Its memory use has not been measured on this host.

### Host settings

`host.json` is optional. It must be a regular `root:root` file that only root can
write. Unknown keys and wrong values are refused before anything is stopped. Without
the file, or without a key, the staging stack behaves as described above. To turn a
setting off on a test host, remove its key and keep the file: its presence also makes
the deploy check the new image without touching the serving stack.

`test_host` (default `false`) switches on the
[features of a test host](CHARACTER_SERVICES.md#features-on-a-test-host-only),
including staff write access to the data browser, privileged grants and security
edits. A test host that had them must set it. It never applies on a host with
production state.

```json
{
  "test_host": true,
  "keep_database": true,
  "edge": true,
  "tunnel": "host",
  "limits": {
    "postgres": {"cpus": 2, "memory": "4g"},
    "portal": {"cpus": 1, "memory": "1g"},
    "portal-public": {"cpus": 2, "memory": "1g"},
    "worker": {"cpus": 1, "memory": "768m"},
    "staging-gateway": {"cpus": 0.5, "memory": "256m"},
    "mail": {"cpus": 0.1, "memory": "192m"},
    "cloudflared": {"cpus": 0.25, "memory": "128m"},
    "ingress": {"cpus": 0.1, "memory": "128m"},
    "sample-feed": {"cpus": 0.05, "memory": "64m"},
    "character-services": {"cpus": 0.1, "memory": "64m"}
  }
}
```

This is the example for 8 cores and 22 GB: portal PostgreSQL 4g, the portal
processes and gateway 3g, the small services 576m, which is what they have without
`limits`. With Game 5g, Game PostgreSQL 3g and the edge 256m that is just under
16 GB. The rest is for the system and for image builds,
which have no memory limit. Browser qualification needs up to 7 GB more, so prefer
`--deploy-only` while Game runs. The PostgreSQL settings do not depend on the limit:
the default 128 MB of shared buffers fits, and the rest of the limit serves as page
cache. `limits` changes only the serving stack.

### The published portal image

`"portal_image": "ghcr.io/oteryn/oteryn-full-stack-portal"` in `host.json` makes a
deploy of `<sha>` first pull `<that name>:<sha>` instead of building the portal. No
other value is accepted.

Setting it trusts everyone who can write to that GHCR package. The revision label is
written by whoever publishes the image, so it does not show who built it or from what,
and such an image runs with the portal's secrets. The key is for a test host; the
deploy refuses it on the production host.

The image must carry the label
`org.opencontainers.image.revision=<sha>`, be a Linux image for the Docker host's
architecture and pass `check-image`; otherwise the deploy is refused before anything is
stopped. When there is no image to check, the deploy builds on the host. The
deployment summary says which happened.

The deploy uses its own Docker configuration in `/opt/oteryn-staging/docker`, not the
login of a user. A logged-in user can pull the image first, and the deploy then uses
that local image after the same checks:

```sh
docker pull ghcr.io/oteryn/oteryn-full-stack-portal:<full-sha>
```

The browser and PostgreSQL test images of a qualification are still built on the host.

No workflow of this repository publishes that package today. The full-stack Game gate
builds the portal image on an amd64 runner for pull request heads that touch `portal-rs/`
or `deploy/`, but does not push it. So with the key set, a deploy builds on the host,
unless `<that name>:<full-sha>` was published from elsewhere, built for the host's
architecture with the revision label above.

To switch it on: add `"portal_image"` to `host.json` of the test host, deploy, and read
in the deployment summary whether the image was taken or built. Remove the key to switch
it off.

### Real data instead of sample data

`"sample_data": false` in `host.json` (default `true`) makes a deploy load no sample
data, start no sample feed, ship no synthetic atlas and name no `staging-sample`
authority. Each authority then comes from
[`character-services.env`](CHARACTER_SERVICES.md#real-data-from-game) alone; a value
of `staging-sample` there is refused. A page without its feed shows its unavailable
state. The staff analytics stay off, and the calculators have no staging policy.
A real world enters the world list (`world_status`) through
[`game-route publish`](CHARACTER_SERVICES.md#character-creation).

A database that is not kept is simply empty after the next deploy. For a kept
database that holds sample data, in this order:

1. Set `"sample_data": false` in `host.json`, and the authorities, SANs and flags of
   the real feeds in `character-services.env`.
2. Deploy. The stack now runs without the sample feed; the old sample rows remain.
   Register the real world with
   [`game-route publish`](CHARACTER_SERVICES.md#character-creation), if it is not
   there yet (a database that is not kept needs it after every deploy). The removal
   leaves that world untouched.
3. As root, in the directory of `staging-deploy.py`, run
   `python3 staging-deploy.py remove-sample-data`. It changes nothing and prints, per
   table, what it would remove (`remove <table> <rows>`).
4. Run `python3 staging-deploy.py remove-sample-data --apply`. It stops the worker
   (and the sample feed, if the stack still has one), writes a `pg_dump` to `dumps/`
   as a deploy does, removes the rows in one transaction and starts the worker again.
5. Check: a further dry run shows 0 for every `remove` line, `/readyz` answers, and the
   world, ranking and character pages show only what Game published, or unavailable.

The removal takes only the rows that `staging-sample-data.sql` writes, found by their
fixed IDs or the `staging-sample` authority, and the statistics the worker derived
from them. Accounts, staff, wallets, orders and what people created stay. The sample
premium history is immutable and stays (`kept`). If something people made refers to a
sample world or another row that would go, nothing is removed and the command names
it (`blocked <table or column>`); remove that reference in the portal and run it
again.

Some finished rows stay in the database and can block the removal for good: party
posts marked removed, incidents or maintenance on a sample world, party reports, PvP
set grants, collection battles and character reminders of a sample character, and
appeals of the sample sanction. Nothing is removed then. The supported way out is a fresh database:
set `"sample_data": false`, remove the containers that use the data
volume, remove the volume (`oteryn-staging_data`) and deploy. Its accounts and everything else in it are lost.
A sample catalogue version that is still referred to stays, inactive
(`hidden`). The command is refused on the production host, without `keep_database`,
while a migration is unfinished and, with `--apply`, while `sample_data` is `true`.
To go back, restore the dump as in
[Going back to the previous build](#going-back-to-the-previous-build) with the current
SHA, and remove `sample_data` from `host.json`. The restored dump holds sample data
again. Before you run the restore block, which ends with a deploy, make both edits:
`host.json`, and remove the `data` field from `database-state.json`.

`database-state.json` records whether the kept database holds `sample` or `real` data
(a file without the field means `sample`). A first install sets it, and
`remove-sample-data --apply` changes it to `real`. A deploy refuses, before it stops
anything, `sample_data` `true` on a kept database that holds real data.

### Keeping the database

With `keep_database`, a deploy keeps the `data` volume and replaces the others. Turn
it on before the first deploy. If the volume already exists from an earlier deploy,
the deploy refuses, because the keys of that database are gone; remove the volume
by hand to start over.

- `/opt/oteryn-staging/database-keys.json` (0600) is created once. It holds the
  database password and the keys for TOTP secrets, queued mail and unsubscribe
  links. Back it up together with the dumps; without it the deploy refuses.
- `/opt/oteryn-staging/database-state.json` records the installation. It says
  `pending` until all first-install data is loaded. If a deploy stops before that,
  the next one drops the volume and starts over: that database never served anyone.
- Test accounts, the sample data and the registration switch are applied on the first
  install only. A later deploy migrates, adds legal documents that nobody has edited,
  renews the offline password ranges when needed and imports `store-catalog.json` only
  if the file changed. A catalogue that staff activated in the panel therefore stays.
  Newer sample data in a branch does not reach a kept database.
- Turning `keep_database` off again is refused while `database-state.json` exists.
  Remove that file to let the next deploy discard the database.

Before migrations, each later deploy writes a checked `pg_dump -Fc` to
`/opt/oteryn-staging/dumps/<UTC time>-<build>.dump` (root only). The name carries the
build that last migrated that database. A failed dump stops the deploy before any
migration; the old stack is already down then, and the database is untouched. The
migration may take two hours; after that its container is removed and the deploy fails.
After a failed migration the next dumps keep the older build's name but can hold part
of the newer schema. They end in `-partial.dump` until a migration succeeds; go back
with the newest dump without that mark. The last seven dumps stay, partial ones
included, and the newest dump without the mark is one of them however many partial
ones follow it. Every retry of a deploy adds one, so copy a dump you may need to another
place first. The deploy refuses before the teardown when the disk has less
free space than the size of the volume plus 2 GB.

### Going back to the previous build

An older image does not undo a migration, and it refuses a newer schema. Going back
means restoring the dump taken before the newer build. Later writes stay in the
previous database. The older SHA must again be the head of a `codex/*` or `staging/*`
branch. Keep a copy of the dump elsewhere first. Allow disk space for both
databases. The block holds the deployment lock until the final deploy, which
takes its own lock. It refuses a missing, empty or unlistable dump and requires
setting `allow_partial=yes` for a partial dump. Restoring a partial dump keeps
`migration-unfinished` set so subsequent dumps stay marked partial until a
successful migration. PostgreSQL must be running.
A failed restore leaves the live database in place, the writers stopped and
the unfinished marker set. Inspect the printed scratch database before removing
it and retrying. After a successful swap, keep the printed previous database
until you have verified the deployment and can drop it manually.

```sh
(
set -euo pipefail
cd /opt/oteryn-staging
exec 9>>deployment.lock
flock -n 9
dump=dumps/<UTC time>-<build>.dump
allow_partial=no
test -s "$dump"
case $dump in *-partial.dump) test "$allow_partial" = yes ;; esac
docker exec -i oteryn-staging-postgres-1 pg_restore --list < "$dump" >/dev/null
for service in portal portal-public worker sample-feed; do
  container=$(docker ps -aq --filter "name=^oteryn-staging-$service-1\$")
  if [ -n "$container" ]; then docker stop "$container"; fi
done
touch migration-unfinished
suffix=$(date -u +%Y%m%d%H%M%S)_$$
scratch=portal_restore_$suffix
previous=portal_previous_$suffix
echo "Restoring into $scratch"
docker exec oteryn-staging-postgres-1 createdb -U portal "$scratch"
docker exec -i oteryn-staging-postgres-1 pg_restore -U portal -d "$scratch" \
  --exit-on-error --single-transaction < "$dump"
# Clear the digest before the swap so an interruption cannot leave a stale match.
python3 - <<'PYTHON'
import json
import os
import tempfile

path = 'database-state.json'
with open(path) as stream:
    state = json.load(stream)
state['catalogue'] = None
with tempfile.NamedTemporaryFile(mode='w', dir='.', delete=False) as stream:
    json.dump(state, stream)
    stream.flush()
    os.fsync(stream.fileno())
os.replace(stream.name, path)
PYTHON
docker exec oteryn-staging-postgres-1 psql -X -U portal -d postgres -v ON_ERROR_STOP=1 \
  --single-transaction -c "ALTER DATABASE portal_e2e_staging RENAME TO $previous" \
  -c "ALTER DATABASE $scratch RENAME TO portal_e2e_staging"
echo "Previous database retained as $previous"
case $dump in
  *-partial.dump) touch migration-unfinished ;;
  *) rm -f migration-unfinished ;;
esac
exec 9>&-
python3 staging-deploy.py deploy <older full-sha> --deploy-only
)
```

The older build writes a dump of its own before it migrates. That dump still carries the
name of the newer build, although it holds the restored data; dumps after a successful
deploy carry the older build's name again. The same steps with the current SHA restore
a dump without changing the build. A dump
holds only the portal database. The signing custody and evidence witness under
`character-services-state/` stay as they are and can be ahead of a restored database;
agree on that with the Game coordinator. The next deploy imports the host catalogue again,
even if `store-catalog.json` is unchanged.
