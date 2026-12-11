# Oracle staging character services and game login

The optional host file `/opt/oteryn-staging/character-services.env` must be a
nonempty regular file owned by root:root with mode 0600. Use one literal UTF-8
`KEY=VALUE` per line. Blank lines and full-line comments are accepted. Values,
including JSON, use their literal spelling without shell quotes or expansion.
The staging CLI regenerates `portal.env` on each deploy. The staging stack uses
Compose v2.30 or later for literal environment files. `OTERYN_ENV` stays
`testing` and cannot be overridden.

With the host file absent, the standard staging configuration and fixtures apply.
Store, payments, Bazaar, commerce, shop, refunds and season pass remain off and
their settings are refused. The Wallet switch is for the character rename fee.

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
| `PORTAL_CHARACTER_SERVICES_EXCHANGE_ENABLED` | Private v2 command switch | Boolean | Owner |
| `PORTAL_CHARACTER_SERVICES_PROJECTION_ENABLED` | Private v2 snapshot and watermark switch | Boolean | Owner |
| `PORTAL_GAME_RESTORE_NOTICE_ENABLED` | Private restore-notice switch | Boolean | Owner |
| `OTERYN_WALLET_ENABLED` | Wallet switch required for paid rename | Boolean | Owner |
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

### Game client login

The owner supplies the OAuth client registration. The shape of the one-line
`PORTAL_OAUTH_CONFIG` is:

```json
{"enabled":true,"clients":[{"client_id":"<registered-client-id>","redirect_uris":["http://127.0.0.1/callback"]}]}
```

Proposed client ID: `oteryn-game-client-staging`. Register the callback path
the desktop client implements. With the IPv4 loopback registration above, the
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
| `OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED` | Native remembered-device routes switch | Boolean | Owner |
| `OTERYN_NATIVE_DEVICE_PROJECTION_AUTHORITY` | Roster authority used by remembered devices | Authority identifier | Game coordinator |
| `OTERYN_NATIVE_TLS_BIND` | Native device HTTPS bind | IPv4 wildcard with a distinct unprivileged TCP port | Staging operator |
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

The opt-in `character-services` Compose profile publishes the configured
listener ports on host IPv4 loopback. The relay passes TCP bytes to
`portal-public`. Game mTLS and native HTTPS terminate in Portal. The admission
issuer and the gateway release-health listener stay inside the Portal network
namespace. The gateway's published loopback port carries HTTP. The operator
configures the Caddy or Cloudflare path for remote PC access, using HTTPS for
the gateway and TCP/TLS passthrough for the native HTTPS listener where used.
The Game mTLS port is for the trusted Game peer on the host. Keep it out of the
desktop-facing edge routes.

Remove the host file and redeploy to return to the standard staging profile.
As with any staging replacement, coordinate the reset of the disposable
database with the Game coordinator.
