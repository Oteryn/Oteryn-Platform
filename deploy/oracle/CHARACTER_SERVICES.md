# Oracle staging character services and game login

The optional host file `/opt/oteryn-staging/character-services.env` must be a
nonempty regular file owned by root:root with mode 0600. Use one literal UTF-8
`KEY=VALUE` per line. Blank lines and full-line comments are accepted. Values,
including JSON, use their literal spelling without shell quotes or expansion.
The staging CLI regenerates `portal.env` on each deploy. The staging stack uses
Compose v2.30 or later for literal environment files. `OTERYN_ENV` stays
`testing` and cannot be overridden.

With the host file absent, the standard staging configuration and fixtures apply.

### Paid services

Every staging deployment sells with the portal's built-in dummy payment
provider. No host file, Game peer or payment provider account is needed for
coin top-up, account coin purchase, coin gifts, coin and Premium-day codes, the
season pass with its Premium-day rewards, and the wallet and payment history. The staging CLI creates a new test payment key on
each deploy and sets two example packages named as tests. Their prices are
examples. The portal accepts this provider only outside production.

The CLI owns these switches and refuses them in the host file. Still off:

- Bazaar: it needs its own Game peer, keys and fence files.
- Coin maturity and coin operation authorization: with either on, the Store
  refuses services.
- Refunds: sandbox coin refunds need coin maturity.
- Game login history and the collection journal read: they need the Game
  progress feed. Analytics ingest needs its Game peer.
- Cosmetic Store products: the portal refuses them.
- Free sex change in the portal: the Store sells it.

### Features on a test host only

With `"test_host": true` in [`host.json`](README.md#test-host), on a host without
production state, the CLI also turns on account consents,
signup email correction, the native-device and store-order pages, public profile
details, the journal export and the entitlement ledger. With a staff host it adds
account security edits, privileged grants, analytics (shown as unavailable
without ingest), the data browser in `write` mode, staff commerce with the dummy
provider, payment review and the store catalogue panel. Each deploy makes a new
dummy-provider key in the run directory. The serving `portal-public` gets that key only
with a staff host. Without the opt-in, which defaults to `false`, and on a host
with production state all of these stay off.

### Store purchase and delivery

Store purchase needs the Game keys below and a catalogue file.

| Key | Holds | Format | Source |
| --- | --- | --- | --- |
| `PRODUCTS_ENTITLEMENTS_STORE_SOURCE_AUTHORITY` | Store wire source authority | 1–128 ASCII letters, digits or `._:/-` | Game coordinator |
| `PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY` | Store peer identity | Single DNS SAN | Game peer certificate SAN |
| `PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_MTLS_CLIENT_IDENTITY` | Premium snapshot peer identity | Single DNS SAN | Game peer certificate SAN |
| `PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS` | Product kinds on sale; optional | JSON list from `ITEM`, `PREMIUM_TIME` and `SERVICE`; default `["ITEM","PREMIUM_TIME"]` | Owner and Game coordinator |

The first three are all or none. With them, the four `OTERYN_INTERNAL_TLS_*`
keys, `PORTAL_LCFA_INTERNAL_IDENTITY` and `OTERYN_LCFA_SOURCE_AUTHORITY` are
required, and also `PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY` when the
restore-notice switch is on. Every identity in the file, also in the JSON maps,
must be a DNS name that is used once. `PORTAL_CHARACTER_COMMAND_IDENTITIES` needs
lowercase names of at most 128 characters. The CLI refuses anything incomplete
or wrong before it touches the running stack. It then turns on purchase, delivery
and Premium snapshots itself.

Add `SERVICE` only after the rollout steps in section 9 of
`docs/contracts/OTERYN_V2_STORE_SERVICE_KIND_AMENDMENT_2026-12-22.md`: the Game
catalogue and the scenarios come first.

The catalogue is `/opt/oteryn-staging/store-catalog.json`, the Store catalogue
JSON from the Game coordinator. It must be a regular file owned by root:root,
not writable by group or others, at most 16 MiB. The CLI copies it, mounts the
copy read-only and loads it with `seed store-catalog` after the test accounts.
Without the file, purchase stays off and delivery stays on. A file the portal
rejects stops the deployment after the old stack is down, so take it unchanged
from a build that passed the Game catalogue checks.

The deployment summary (`staging-deploy.py logs`) starts with one line that says
whether Store purchase is on, with its kinds, or why it is off.

### Character routes and identities

| Key | Holds | Format | Source |
| --- | --- | --- | --- |
| `OTERYN_CHARACTER_SERVICES_ENABLED` | Browser service switch | Boolean | Owner |
| `OTERYN_CHARACTER_SERVICES_SCHEDULE_ENABLED` | Schedule deletion switch | Boolean | Owner |
| `OTERYN_CHARACTER_SERVICES_CANCEL_ENABLED` | Cancel deletion switch required for scheduling | Boolean | Owner |
| `OTERYN_CHARACTER_SERVICES_RENAME_ENABLED` | Rename switch | Boolean | Owner |
| `OTERYN_CHARACTER_SERVICES_PROJECTION_ENABLED` | Browser service projection switch | Boolean | Owner |
| `OTERYN_CHARACTER_SERVICES_EXCHANGE_ENABLED` | Browser command exchange switch | Boolean | Owner |
| `OTERYN_CHARACTER_COMMANDS_ENABLED` | Browser v1 command switch | Boolean | Owner |
| `PORTAL_CHARACTER_COMMANDS_ENABLED` | Private v1 command switch | Boolean | Owner |
| `OTERYN_CHARACTER_COMMAND_CREATE_ENABLED` | Create-character command switch; off unless `true` | Boolean | Owner |
| `OTERYN_CHARACTER_CREATE_WEB_ENABLED` | Character creation pages and signup character; off unless `true` | Boolean | Owner |
| `OTERYN_CHARACTER_CREATE_VOCATIONLESS_ENABLED` | Creation without a vocation on worlds whose Game policy says so; off unless `true` | Boolean | Owner |
| `PORTAL_CHARACTER_SERVICES_EXCHANGE_ENABLED` | Private v2 command switch | Boolean | Owner |
| `PORTAL_CHARACTER_SERVICES_PROJECTION_ENABLED` | Private v2 snapshot and watermark switch | Boolean | Owner |
| `PORTAL_GAME_RESTORE_NOTICE_ENABLED` | Private restore-notice switch | Boolean | Owner |
| `OTERYN_WALLET_ENABLED` | Wallet switch; `false` is refused because sandbox sales use the wallet | Boolean | Owner |
| `OTERYN_LCFA_ENABLED` | Owner roster projection switch | Boolean | Owner |
| `OTERYN_CHARACTER_SERVICES_COMMAND_AUTHORITY` | Browser v2 command authority matching the private command authority | Authority identifier | Game coordinator |
| `OTERYN_CHARACTER_SERVICES_PROJECTION_AUTHORITY` | Browser v2 projection authority matching the private projection authority | Authority identifier | Game coordinator |
| `PORTAL_CHARACTER_SERVICES_PROJECTION_AUTHORITY` | Private v2 projection source authority | Authority identifier | Game coordinator |
| `OTERYN_CHARACTER_SERVICES_CLOCK_UNCERTAINTY_SECONDS` | Browser projection clock bound | Unsigned 16-bit decimal seconds | Game coordinator |
| `PORTAL_CHARACTER_SERVICES_CLOCK_UNCERTAINTY_SECONDS` | Private projection clock bound | Unsigned 16-bit decimal seconds | Game coordinator |
| `PORTAL_CHARACTER_SERVICES_FRESHNESS_SECONDS` | Private projection freshness | Decimal seconds in the range 1–30 | Game coordinator |
| `OTERYN_CHARACTER_RENAME_PRODUCT_ID` | Rename product identifier | 1–64 ASCII letters, digits or `._:-` | Owner product decision |
| `OTERYN_CHARACTER_RENAME_PRODUCT_VERSION` | Rename product revision | Positive signed 32-bit decimal integer | Owner product decision |
| `OTERYN_CHARACTER_RENAME_PRICE` | Rename cost in Coins | Positive signed 64-bit decimal integer | Owner product decision |
| `OTERYN_CHARACTER_COMMAND_SOURCE_AUTHORITY` | Browser v1 source authority | Authority identifier | Game coordinator |
| `PORTAL_CHARACTER_COMMAND_SOURCE_AUTHORITY` | Private command and receipt authority | Authority identifier | Game coordinator |
| `PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY` | Restore-notice source authority | Authority identifier | Game coordinator |
| `OTERYN_LCFA_SOURCE_AUTHORITY` | Live roster source, shared with service owner checks | Authority identifier | Game coordinator |
| `PORTAL_LCFA_INTERNAL_IDENTITY` | Roster producer identity | Single DNS SAN | Game peer certificate SAN |
| `PORTAL_CHARACTER_COMMAND_IDENTITIES` | Command peer identities | One-line JSON object mapping DNS SANs to empty arrays | Game peer certificate SANs |
| `PORTAL_CHARACTER_SERVICES_IDENTITY` | Service projection peer identity | Single DNS SAN | Game peer certificate SAN |
| `PORTAL_GAME_RESTORE_NOTICE_IDENTITY` | Restore peer identity | Single DNS SAN | Game peer certificate SAN |
| `OTERYN_INTERNAL_TLS_BIND` | Container mTLS listener | IPv4 wildcard with a distinct unprivileged TCP port | Staging operator |
| `OTERYN_INTERNAL_TLS_CERT_FILE` | mTLS server chain | Container PEM file path | Internal CA |
| `OTERYN_INTERNAL_TLS_KEY_FILE` | mTLS server private key | Container PEM file path | Staging TLS custody |
| `OTERYN_INTERNAL_TLS_CLIENT_CA_FILE` | Game client certificate trust roots | Container PEM file path | Internal CA |

Booleans are the literal strings `true` and `false`. Use separate peer SANs
per purpose. Register the corresponding Game publisher authorities and shared
LCFA/service epoch with the Game coordinator. When the Game LCFA peer is
configured, the fresh deployment hands the private roster feed to Game and
retains the other synthetic feeds. Allow submissions after Game publishes both
fresh owner projections. Keep receipt and projection switches on when pausing
submissions to drain existing work.

### Character creation

Creation is off unless the file turns it on. For the creation pages set all of:

- `OTERYN_CHARACTER_CREATE_WEB_ENABLED`, `OTERYN_CHARACTER_COMMAND_CREATE_ENABLED`,
  `OTERYN_CHARACTER_COMMANDS_ENABLED` and `PORTAL_CHARACTER_COMMANDS_ENABLED` to `true`;
- `OTERYN_CHARACTER_COMMAND_SOURCE_AUTHORITY` and
  `PORTAL_CHARACTER_COMMAND_SOURCE_AUTHORITY` to the same value;
- at least one identity in `PORTAL_CHARACTER_COMMAND_IDENTITIES`;
- the four `OTERYN_INTERNAL_TLS_*` keys;
- the Game roster: `PORTAL_LCFA_INTERNAL_IDENTITY` and
  `OTERYN_LCFA_SOURCE_AUTHORITY`, with `OTERYN_LCFA_ENABLED` not `false`.

The portal itself does not need the Game roster to queue a creation. The deploy
asks for it because without it a created character never shows in the account.
When either of the first two switches is `true`, the CLI refuses a missing or
wrong setting before it touches the running stack.

`OTERYN_CHARACTER_CREATE_VOCATIONLESS_ENABLED` also needs the creation command switch.
Turn it on only after the running Game accepts create intent 3 and bootstrap intent 5
and publishes a creation policy for every world. Before an older Game starts, turn it
off, stop the policy publisher and drain or reconcile pending version 3 creations:
an older Game cannot read them. While it is off the portal asks for a vocation
everywhere and ignores stored policies.

The world choices are the rows of the portal's `world_status` table, not a key of
this file. A fresh staging database holds the sample worlds; Game rejects a
creation for a world that it does not serve.

To register the real test world, publish its route on the host, as root, after a
deploy. The command uses a staff account with `game.world.admin` and takes the ids,
host, port and TLS name that the Game coordinator gives:

```sh
actor=$(docker exec oteryn-staging-postgres-1 psql -U portal -d portal_e2e_staging -tAc \
  "SELECT id FROM accounts WHERE email='staff-game-admin@staging.invalid'")
docker exec oteryn-staging-portal-1 /app/oteryn-portal game-route publish --actor "$actor" \
  '{"worldId":"<Game world UUIDv7>","name":"<world name>","region":"<region>",
    "channelId":"<Game channel UUIDv7>","host":"<game host name>","port":<port>,
    "tlsServerName":"<certificate DNS name>","version":1}'
```

It writes the `world_status` row the creation pages read: `id` is `worldId`, which
must be Game's world UUIDv7, `name` is the world name and `location` is `region`.
`pvp_type` stays empty, which the pages accept. An identical rerun changes nothing; a
changed route needs a higher `version`. Without `keep_database`, the next deploy
discards the world.

### Game client login

The owner supplies the OAuth client registration. The shape of the one-line
`PORTAL_OAUTH_CONFIG` is:

```json
{"enabled":true,"clients":[{"client_id":"<client UUID>","redirect_uris":["http://127.0.0.1/callback"]}]}
```

The portal finishes a login only for a lowercase RFC 4122 UUID, version 1 to 8. An
older file with another `client_id` is now refused before anything is stopped: give
the client such a UUID first.

The client ID must be a lowercase UUID, for example
`019a0000-0000-7000-8000-0000000c11e7`, and the database must hold an enabled row for
it. Any other ID signs the player in, but the portal then refuses the character list
and the game ticket with `401`. On a host without production state, a deploy registers every `client_id`
of a configuration with `"enabled": true`, after the migration. It also enables such a
row again, so remove a client from the file to keep it disabled. To register one
without a deploy:

```sh
docker exec oteryn-staging-portal-1 /app/oteryn-portal seed oauth-native-client \
  '{"clientId":"<client UUID>"}'
```

Register the callback path the desktop client implements. With the IPv4 loopback registration above, the
client can request `http://127.0.0.1:<runtime-port>/callback`. The host and
literal path must match the registration. The client uses the HTTPS portal URL
from `/opt/oteryn-staging/public-origin`, the registered client ID, and the
operator-provided login/gateway host and port. If the client uses remembered
devices, also supply its native HTTPS listener address and trust roots.

| Key | Holds | Format | Source |
| --- | --- | --- | --- |
| `PORTAL_OAUTH_CONFIG` | OAuth switch and registered desktop clients | One-line JSON with Boolean `enabled` and array of `client_id` and `redirect_uris` objects | Owner and client coordinator |
| `GATEWAY_NATIVE_LOGIN_ENABLED` | Gateway login switch | Boolean | Owner |
| `GATEWAY_NATIVE_PROTOCOL3_ENABLED` | Gateway protocol 3 switch | Boolean | Owner and Game coordinator |
| `PORTAL_NATIVE_PROTOCOL3_ENABLED` | Portal protocol 3 admission switch | Boolean | Owner and Game coordinator |
| `PORTAL_GAME_TICKETS_ENABLED` | One-shot game-ticket issuance switch | Boolean | Owner |
| `PORTAL_NATIVE_ADMISSIONS_ENABLED` | Gateway-to-Portal admission switch | Boolean | Owner |
| `PORTAL_NATIVE_ADMISSION_GRANTS_ENABLED` | Fresh admission signing switch | Boolean | Owner and Game coordinator |
| `PORTAL_NATIVE_ADMISSION_BIND` | Private issuer bind shared with the gateway | IPv4 loopback with an unprivileged TCP port | Staging operator |
| `OTERYN_PLATFORM_BASE_URL` | Gateway issuer endpoint matching the private admission bind | HTTP URL with the exact loopback address and port | Staging operator |
| `GATEWAY_LISTEN_ADDR` | Gateway HTTP bind in the Portal network namespace | IPv4 wildcard with a distinct unprivileged TCP port | Staging operator |
| `OTERYN_PLATFORM_SERVICE_TOKEN_FILE` | Gateway bearer credential file | Container path to an owner-only token file | Staging token custody |
| `PORTAL_GATEWAY_TOKEN_SHA256_FILE` | Portal verifier for the same gateway token | Container path to an owner-only 64-hex SHA-256 digest file | Staging token custody |
| `PORTAL_NATIVE_ADMISSION_KEY_CUSTODY_FILE` | Encrypted admission signing snapshot | Container path directly under `/run/character-services-state/custody/` | Staging signing custody |
| `PORTAL_NATIVE_ADMISSION_KEY_WRAPPING_KEY_FILE` | Admission snapshot wrapping key | Container path to an owner-only file of 32 raw bytes | Staging signing custody |
| `OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED` | Native remembered-device routes switch. Raise `OTERYN_NATIVE_TLS_MAX_CONNECTIONS` to 512 first | Boolean | Owner |
| `OTERYN_NATIVE_DEVICE_PROJECTION_AUTHORITY` | Roster authority used by remembered devices | Authority identifier | Game coordinator |
| `OTERYN_NATIVE_TLS_BIND` | Native device HTTPS bind | IPv4 wildcard with a distinct unprivileged TCP port | Staging operator |
| `OTERYN_NATIVE_TLS_HOST` | Public name of the native device listener; with `"edge": true` it is required next to the bind | One lower-case host name, not the website or staff host | Staging operator |
| `OTERYN_NATIVE_TLS_MAX_CONNECTIONS` | Open connections the native device listener accepts at once; optional, default 64 | Whole number from 1 to 4096 | Staging operator |
| `OTERYN_NATIVE_TLS_CERT_FILE` | Native HTTPS server chain | Container PEM file path | Internal CA |
| `OTERYN_NATIVE_TLS_KEY_FILE` | Native HTTPS server private key | Container PEM file path | Staging TLS custody |
| `GAME_AUTH_NATIVE_EVIDENCE_ENABLED` | Native evidence ingress switch | Boolean | Owner |
| `GAME_AUTH_NATIVE_EVIDENCE_ACTIVATED` | Qualified native evidence activation | Boolean | Owner and Game coordinator |
| `GAME_AUTH_NATIVE_EVIDENCE_MTLS_CLIENT_IDENTITY` | Evidence producer identity | Single DNS SAN | Game peer certificate SAN |
| `GAME_AUTH_NATIVE_EVIDENCE_HIGH_WATER_DIRECTORY` | Persistent evidence witness directory | `/run/character-services-state/witness` | Staging operator |
| `GAME_AUTH_NATIVE_EVIDENCE_SOURCE_AUTHORITY` | Evidence producer authority | Authority identifier | Game coordinator |
| `GAME_AUTH_NATIVE_EVIDENCE_FRESH_ACCOUNT_PURPOSE` | Account evidence purpose | Bounded printable ASCII identifier | Game coordinator |
| `GAME_AUTH_NATIVE_EVIDENCE_FRESH_ACCOUNT_SCOPE` | Account evidence scope | Bounded printable ASCII identifier | Game coordinator |
| `GAME_AUTH_NATIVE_EVIDENCE_FRESH_KEY_PURPOSE` | Signing trust and key evidence purpose | Bounded printable ASCII identifier | Game coordinator |
| `GAME_AUTH_NATIVE_EVIDENCE_CLOCK_UNCERTAINTY_SECONDS` | Explicit evidence clock bound | Decimal seconds in the range 0–5 | Game coordinator |
| `GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_ENABLED` | Native scope-assignment ingress switch | Boolean | Owner and Game coordinator |
| `GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_IDENTITIES` | Scope-assignment peer grants | One-line JSON object mapping DNS SANs to arrays of `<world UUID>/<channel UUID>` | Game coordinator and peer certificate SANs |
| `GAME_AUTH_NATIVE_RUNTIME_STATUS_ENABLED` | Game runtime-status ingress switch | Boolean | Owner and Game coordinator |
| `GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES` | Runtime-status peer grants | One-line JSON object mapping DNS SANs to arrays of `<world UUID>/<channel UUID>` | Game coordinator and peer certificate SANs |
| `GAME_AUTH_NATIVE_EVENT_INSTANCES_ENABLED` | Active event observation ingress switch. Requires the runtime-status switch and uses its peer grants | Boolean | Owner and Game coordinator |
| `OTERYN_IP_BANS_ENABLED` | IP ban staff page, expiry job and v2 command routes switch. A ban has no effect until the game confirms it | Boolean | Owner and Game coordinator |
| `OTERYN_IP_BANS_POLICY_REVISION` | Revision of the IP ban policy written into new commands; optional, default 1 | Whole number from 1 | Owner |
| `OTERYN_IP_BANS_READER_IDENTITY` | Peer that reads IP ban commands | Single DNS SAN | Game peer certificate SAN |
| `OTERYN_IP_BANS_RESULTS_IDENTITY` | Peer that returns IP ban results. Must differ from the reader | Single DNS SAN | Game peer certificate SAN |
| `OTERYN_NAME_LOCK_STREAM_ENABLED` | Name lock staff page and stream route switch. A lock works only after the game reads it | Boolean | Owner and Game coordinator |
| `OTERYN_NAME_LOCK_STREAM_IDENTITY` | Peer that reads name locks; used for nothing else | Single DNS SAN | Game peer certificate SAN |
| `OTERYN_PREMIUM_SCROLL_GRANTS_ENABLED` | Premium scroll route switch. Also needs `OTERYN_PREMIUM_ENABLED` | Boolean | Owner and Game coordinator |
| `OTERYN_PREMIUM_SCROLL_GRANTS_IDENTITY` | Peer that asks for the days of used Premium scrolls; used for nothing else | Single DNS SAN | Game peer certificate SAN |

`PORTAL_NATIVE_ADMISSION_REQUESTS_PER_MINUTE` is not a key of this file, so
staging uses the default of 600 game login requests a minute. The
[order for raising it](README.md#game-login-budget) applies to every portal
that sets it.

### Real data from Game

These keys need `"sample_data": false` in [`host.json`](README.md#real-data-instead-of-sample-data)
and are refused while the sample data is on. Each is optional, and a flag stays
off unless this file or the test-host switches turn it on. An ingest flag needs
the authority, the SAN and the Game mTLS listener; every other flag set to
`true` needs the authority. `PORTAL_GUILDS_ENABLED=true` and
`PORTAL_HOUSES_SERVING_ENABLED=true` here also need
`PORTAL_G4_PUBLIC_SERVING_QUALIFIED=true`; death pages have no key of their own and
follow the same qualification. The character watches also need
`PORTAL_DEATHS_V2_INGEST_ENABLED=true` and `OTERYN_LCFA_SOURCE_AUTHORITY`, and are
refused if this file sets `OTERYN_LCFA_ENABLED` to anything but `true`. With `"sample_data": false`,
`OTERYN_CHARACTER_SERVICES_ENABLED=true` or `OTERYN_LCFA_ENABLED=true` in this file
also needs `OTERYN_LCFA_SOURCE_AUTHORITY`.

| Key | Holds | Format | Source |
|---|---|---|---|
| `PORTAL_PUBLIC_PROJECTIONS_ENABLED` | Public projection ingest and serving | `true` or `false` | Owner |
| `PORTAL_PUBLIC_PROJECTIONS_AUTHORITY` | The one Game authority whose publications are accepted and shown | Authority identifier | Game coordinator |
| `PORTAL_PUBLIC_PROJECTIONS_SAN` | Game publisher identity | Single DNS SAN, used by no other identity | Game peer certificate SAN |
| `PORTAL_PUBLIC_PROJECTIONS_REQUESTS_PER_MINUTE` | Publisher request budget; optional | Whole number from 1 to 6000 | Staging operator |
| `PORTAL_WORLD_DAILY_WORLDS` | Worlds of the daily world reports | Up to 256 distinct UUIDv7 ids, comma separated | Game world registry |
| `PORTAL_DEATHS_V2_INGEST_ENABLED` | Character deaths ingest | `true` or `false` | Owner and Game coordinator |
| `PORTAL_GUILDS_INGEST_ENABLED` | Guild ingest | `true` or `false` | Owner and Game coordinator |
| `PORTAL_HOUSES_INGEST_ENABLED` | House ingest | `true` or `false` | Owner and Game coordinator |
| `PORTAL_G4_SKILLS_INGEST_ENABLED` | Character skills ingest | `true` or `false` | Owner and Game coordinator |
| `PORTAL_G4_ACHIEVEMENTS_INGEST_ENABLED` | Character achievements ingest | `true` or `false` | Owner and Game coordinator |
| `PORTAL_G4_EQUIPMENT_INGEST_ENABLED` | Character equipment ingest | `true` or `false` | Owner and Game coordinator |
| `PORTAL_G4_OUTFIT_INGEST_ENABLED` | Character outfit ingest | `true` or `false` | Owner and Game coordinator |
| `PORTAL_WORLD_DAILY_INGEST_ENABLED` | Daily world report ingest | `true` or `false` | Owner and Game coordinator |
| `PORTAL_STATS_WORLD_TOTALS_ENABLED` | World totals ingest and serving | `true` or `false` | Owner and Game coordinator |
| `PORTAL_STATS_ONLINE_INTERVALS_ENABLED` | Online interval ingest | `true` or `false` | Owner and Game coordinator |
| `PORTAL_GUILDS_ENABLED` | Guild pages | `true` or `false` | Owner |
| `PORTAL_HOUSES_SERVING_ENABLED` | House pages | `true` or `false` | Owner |
| `PORTAL_G4_SKILLS_SERVING_ENABLED` | Character skills on pages | `true` or `false` | Owner |
| `PORTAL_G4_ACHIEVEMENTS_SERVING_ENABLED` | Character achievements on pages | `true` or `false` | Owner |
| `PORTAL_G4_EQUIPMENT_SERVING_ENABLED` | Character equipment on pages | `true` or `false` | Owner |
| `PORTAL_G4_OUTFIT_SERVING_ENABLED` | Character outfit on pages | `true` or `false` | Owner |
| `PORTAL_G4_PUBLIC_SERVING_QUALIFIED` | Public serving of the guild, house, death and character family pages | `true` or `false` | Owner |
| `PORTAL_WORLD_DAILY_PUBLIC_ENABLED` | Public daily world reports | `true` or `false` | Owner |
| `PORTAL_STATS_WATCHES_ENABLED` | Character watches | `true` or `false` | Owner |
| `PORTAL_STATS_WATCHES_G4_QUALIFIED` | Qualification of the watches | `true` or `false` | Owner |

### World catalogue push

These keys reach only `portal-public`, which serves
`POST /internal/v1/world-catalog/publications` to Game through the
`character-services` relay. The relay passes TCP bytes, so no proxy limits the
body or the path. They work in both data modes. Each publisher SAN must differ
from the other peer identities. An enabled push also sets
`OTERYN_WORLD_CATALOG_PUBLICATION_ENABLED=true` for `portal-public`, without which
the wiki would not move. The deploy checks what the portal checks at start:
publisher IDs and SANs (lowercase DNS names) and worlds are unique, IDs and epochs
use lowercase letters, digits, `.`, `_` and `-`, `ruleset_id` and
`content_profile_id` are `name:name`, and UUIDs are lowercase. The push replaces a
pinned catalogue source, so this file accepts none of its settings.

Before it stops anything, the deploy also refuses an enabled push when:

- the deployed SHA has no world catalogue push;
- the publisher of the primary world has the epoch `preproduction-unallocated`,
  which the portal never activates;
- `host.json` does not give `portal-public` at least 1g, for example
  `"limits": {"portal-public": {"cpus": 0.1, "memory": "1g"}}`.

Wiki entity pages answer "unavailable" until the first push activates. New
records stay hidden until staff show them on `/admin/world`, one by one or a
whole kind at once; a test host with a staff host has that page on.

| Key | Holds | Format | Source |
|---|---|---|---|
| `OTERYN_WORLD_CATALOG_PUSH_ENABLED` | World catalogue push ingress, test host only | `true` or `false` | Owner and Game coordinator |
| `OTERYN_WORLD_CATALOG_PUBLISHERS` | Catalogue publishers and what each may publish | One-line JSON array of `{"publisher_id","san","worlds","authority_epoch","ruleset_id","content_profile_id"}` | Game coordinator and peer certificate SANs |
| `OTERYN_WORLD_CATALOG_PRIMARY_WORLD` | The world shown first | UUID listed by one publisher | Game world registry |
| `OTERYN_WORLD_CATALOG_PUSH_ALLOW_UNALLOCATED_EPOCH` | Test only: accepts a publisher whose epoch is `preproduction-unallocated`; optional | `true` or `false` | Owner and Game coordinator |
| `OTERYN_WORLD_CATALOG_PUSH_MAX_BYTES` | Largest accepted publication; optional | Whole number from 1 to 268435456 | Staging operator |

### Files and networking

Provision the TLS, gateway and wrapping-key files under the root-owned
`/opt/oteryn-staging/character-services-tls/` directory. Reference individual
files as `/run/character-services-tls/<filename>`. The TLS chain and CA files
must be container-readable and protected from group or other writers. Private
keys, the gateway token, its digest and the wrapping key must be owned by
UID 10001 with mode 0400 or 0600. The deploy helper validates the file metadata
and mounts the approved files read-only.

Provision the root-owned `/opt/oteryn-staging/character-services-state/` parent
and its UID-10001, mode-0700 `custody` and `witness` subdirectories when using
admission grants and evidence. The single issuer in `portal-public` mounts
those directories read-write. The operator supplies qualified staging signing
custody and Game publishes the associated trust, roster, scope, and runtime
evidence. Stack replacement preserves host custody and witness state.

On a [test host](README.md#test-host) that keeps its database, create the custody once,
as root, while the stack runs without admission grants. A deploy with
`PORTAL_NATIVE_ADMISSION_GRANTS_ENABLED=true` comes after it, because the portal opens
the custody and never creates it. The command stores the public key in the portal
database and prints it with its key ID, no secret. It takes up to a minute:

```sh
(
set -euo pipefail
cd /opt/oteryn-staging
state=$PWD/character-services-state
test -s character-services-tls/admission-wrapping.key || { echo 'wrapping key is missing or empty' >&2; exit 1; }
test ! -e "$state/custody/admission-wrapping.key" || { echo 'custody already holds a wrapping key' >&2; exit 1; }
trap 'rm -f "$state/custody/admission-wrapping.key"' EXIT
install -m 0600 -o 10001 -g 10001 character-services-tls/admission-wrapping.key "$state/custody/"
docker run --rm --network oteryn-staging_net --env-file "run/$(cat run/current)/portal.env" \
  -e GAME_AUTH_NATIVE_EVIDENCE_FRESH_KEY_PURPOSE=fresh_admission \
  -e GAME_AUTH_NATIVE_EVIDENCE_HIGH_WATER_DIRECTORY=/run/character-services-state/witness \
  -v "$state/custody:/run/character-services-state/custody" \
  -v "$state/witness:/run/character-services-state/witness" \
  "$(docker inspect -f '{{.Config.Image}}' oteryn-staging-portal-1)" \
  seed signing-custody '{"directory":"/run/character-services-state/custody"}'
)
```

The file is `admission-custody.bin` in `custody`; the wrapping key stays in
`character-services-tls/`. Use the evidence purpose that the Game coordinator gives.

#### Lifetime and rotation of the signing key

The signing key on a test host has no expiry date and nothing rotates it: it stays the
active key for as long as its custody and the database that trusts it are kept. The
90-day rotation in the gateway login contract is a production proposal. Rotate here
after any suspicion that the custody and wrapping key were copied, or to rehearse the
rotation with the Game coordinator. Each step is one run of the block below, with
`action` and `kid` set: a `kid` never used before for `stage`, the same one for
`activate`, the old key for `retire`, the leaked key for `revoke`. The issuer holds the custody lock, so the block stops `portal-public`
(players see the portal as down) and starts it again, also after a failure. The gateway
shares the network of `portal-public`, so the block restarts it too.

1. `stage` publishes the new key as next.
2. `activate` a few minutes later switches signing to it. It refuses while the
   publication overlap has not passed; run it again later.
3. `retire` the old key id at least 70 seconds after its last grant.

`revoke` removes a key from trust at once, for a key that leaked. After revoking the
active key, game logins fail until a new key is staged and activated.

```sh
(
set -euo pipefail
cd /opt/oteryn-staging
action=stage
kid=<key id>
state=$PWD/character-services-state
test -s character-services-tls/admission-wrapping.key || { echo 'wrapping key is missing or empty' >&2; exit 1; }
test ! -e "$state/custody/admission-wrapping.key" || { echo 'custody already holds a wrapping key' >&2; exit 1; }
restore() {
  rm -f "$state/custody/admission-wrapping.key"
  docker start oteryn-staging-portal-public-1
  if [ -n "$(docker ps -aq --filter 'name=^oteryn-staging-staging-gateway-1$')" ]; then
    docker restart oteryn-staging-staging-gateway-1
  fi
}
trap restore EXIT
docker stop oteryn-staging-portal-public-1
install -m 0600 -o 10001 -g 10001 character-services-tls/admission-wrapping.key "$state/custody/"
docker run --rm --network oteryn-staging_net --env-file "run/$(cat run/current)/portal.env" \
  -e GAME_AUTH_NATIVE_EVIDENCE_FRESH_KEY_PURPOSE=fresh_admission \
  -e GAME_AUTH_NATIVE_EVIDENCE_HIGH_WATER_DIRECTORY=/run/character-services-state/witness \
  -v "$state/custody:/run/character-services-state/custody" \
  -v "$state/witness:/run/character-services-state/witness" \
  "$(docker inspect -f '{{.Config.Image}}' oteryn-staging-portal-1)" \
  seed signing-key "{\"action\":\"$action\",\"directory\":\"/run/character-services-state/custody\",\"keyId\":\"$kid\"}"
)
```

The command needs `PORTAL_NATIVE_ADMISSION_GRANTS_ENABLED=true` in the deployed
settings. Retry an interrupted step with the same `action` and `kid`.

The opt-in `character-services` Compose profile publishes the configured
listener ports on host IPv4 loopback. The relay passes TCP bytes to
`portal-public`. Game mTLS and native HTTPS terminate in Portal. The admission
issuer and the gateway release-health listener stay inside the Portal network
namespace. The gateway's published loopback port carries HTTP. The operator
configures the Caddy or Cloudflare path for remote PC access, using HTTPS for
the gateway and TCP/TLS passthrough for the native HTTPS listener where used.
The Game mTLS port is for the trusted Game peer on the host. Keep it out of the
desktop-facing edge routes. On a test host, `"edge": true` in `host.json` also
connects the relay to the edge network and gives the gateway port to the edge alone,
without a loopback port; see [Test host](README.md#test-host).

Remove the host file and redeploy to return to the standard staging profile.
As with any staging replacement, coordinate the reset of the disposable
database with the Game coordinator.
