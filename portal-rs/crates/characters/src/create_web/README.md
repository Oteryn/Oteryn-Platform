# Account character creation

Routes: `/{pl|en}/account/characters/new` (GET, POST),
`/{pl|en}/account/characters/suggest` (GET), and
`/{pl|en}/account/characters/requests/{operation}` (GET).
The web router mounts these inside its existing browser-session and CSRF middleware.
The session adapter carries authentication, CSRF and one-use form feedback without a
reverse dependency on the web crate. Input errors redirect with HTTP 302 and preserve
input and the submission key in the session. Successful submissions also redirect
with HTTP 302. Malformed form bodies receive a localized validation response.

All three flags must explicitly equal `true`:

- `OTERYN_CHARACTER_CREATE_WEB_ENABLED`
- `OTERYN_CHARACTER_COMMANDS_ENABLED`
- `OTERYN_CHARACTER_COMMAND_CREATE_ENABLED`

The browser routes and account navigation require a configured internal mTLS listener
in `OTERYN_ENV=testing` or `preprod`, with `PORTAL_CHARACTER_COMMANDS_ENABLED=true`
and at least one dedicated DNS SAN in `PORTAL_CHARACTER_COMMAND_IDENTITIES`.
An invalid identity registry or an identity shared across purposes keeps creation
unavailable. `OTERYN_CHARACTER_COMMAND_SOURCE_AUTHORITY` must be valid and match
`PORTAL_CHARACTER_COMMAND_SOURCE_AUTHORITY` exactly.

T22 already supplies the public durable command API. T44 is absent in the base and
has no dependency branch. The local eligibility seam uses the identity crate's public
account reader and holds the identity row lock across durable command submission.
Only active and pending-verification accounts may attempt creation; missing,
suspended, closed or unreadable account state denies. LCFA does not establish
eligibility or slot capacity. Game checks its own account, world, naming and quota
rules. World choices use the existing registry and display PvP/location metadata. With more
than one world, the form offers server-rendered PvP and location filters.

Naming matches the existing Laravel `CharacterNamePolicy`: ASCII-only input,
normalized case/spaces, 1–3 words, 2–15 letters per word, 3–29 characters total,
reserved staff tokens/phrases, protected product prefixes and offensive words
(`src/name_policy`, shared with Game). The source policy's
retired product prefix is represented by bytes. `reserved_names` adds expiring,
case-insensitive Platform reservations; a deletion producer can set expiry to six
months. Suggestions avoid active Platform reservations but promise no availability.
Game remains the final name registry. Shared PostgreSQL buckets enforce the existing
5 creates/minute and 60 reads/minute budgets per authenticated account.

Status is owner-only and command-specific. A stored Game receipt decides created or
rejected; missing receipts stay pending, including after the intent TTL. No local
placeholder character or projection is written.

Governing references:

- `docs/contracts/OTERYN_V2_CHARACTER_AUTHORITY_COMMAND_CONTRACT.md`
- Laravel `CreateCharacter`, `CharacterNamePolicy`, `CharacterCreationController`,
  `NativeAccountOverviewReadModel` and `CharacterCreationOutcome`
- [Game wire contract, sections 4.2, 4.3, 6.1 and 7](https://github.com/Oteryn/Oteryn-Game/blob/857f15f376907c592bb28d854fccff18a15cdf87/docs/contracts/OTERYN_GAME_CHARACTER_AUTHORITY_COMMANDS_V1.md)

By default the vocation is chosen at character creation (#1937). The form offers two required, server-rendered radio
groups: sex (`Female`, `Male`) and vocation (`Knight`, `Paladin`, `Sorcerer`,
`Druid`, `Monk`). Option values are the exact case-sensitive wire names; only the
labels are localized. A missing, empty or unknown value takes the same path as a bad
name: HTTP 302 back to the form with the input preserved and no command stored. Both
values go into the immutable command binding, so a retry of the same submission with
another sex or vocation conflicts. They travel as create intent v2
(`docs/contracts/fixtures/character-create-v2/`); outfit is not collected.
With `OTERYN_CHARACTER_CREATE_VOCATIONLESS_ENABLED` on, a World whose Game policy leaves
the vocation to the game creates without one (create intent v3). When every offered
World does so the form has no vocation field; when Worlds differ it adds an explicit
"chosen in the game" option naming them. A choice that does not match the World goes
back to the form with its own message.

The module reuses existing T22 golden fixtures without copying them.

Focused tests: `cargo test --locked -p oteryn-characters create_web -- --nocapture`.
Eleven PostgreSQL tests use isolated schemas and read `PORTAL_TEST_DATABASE_URL`;
unset configuration prints a skip notice. They cover duplicate/concurrent submission,
changed-input conflict, unknown/ineligible accounts, bad worlds, expiring reservations,
shared limits, browser feedback, owner isolation, actual receipt publication, every
vocation reaching the stored intent and refused sex/vocation input.

Local qualification used the mounted public router with real browser sessions and
PostgreSQL 18.6. At 360 px, PL/EN pages had no horizontal overflow; labels, keyboard
focus, world filtering, reserved-name feedback, suggestions, creation, exact replay,
CSRF refusal and independent Origin refusal passed. The input contrast measured
16.24:1 in the light theme; the existing design-system tests validate both themes.
A repeated browser submission left exactly one command row.
The browser spec submits the sex and vocation choices (#1937) through the public
router and checks the resulting intent in PostgreSQL.

The public router handles legacy redirects as a fallback for unmatched paths.
The concrete `GET /register` route takes precedence over the legacy `/register`
alias. It serves the registration form or the paused registration page, and redirects
an authenticated user to `/account`.
