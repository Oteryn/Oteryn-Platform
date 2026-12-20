# Game staff staging simulation

From `portal-rs/e2e`, install the locked dependencies with `npm ci`.
List the cases with `npx playwright test -c staging/sim/game-staff/playwright.config.mjs --list`.
For a browser run, install Chromium with `npx playwright install chromium` and omit `--list` after supplying the staging environment.

- `STAGING_BASE_URL` is the deployed HTTPS player origin. It must serve the registration and password-reset forms, readiness endpoint, and staging Mailpit proxy.
- `STAGING_STAFF_URL` is the deployed HTTPS origin serving staff login and the admin and console routes.
- `STAGING_PLAYER_EMAIL_DOMAIN` is a staging mailbox domain captured by Mailpit. The player journeys register new test accounts.
- Set `STAGING_<ROLE>_EMAIL` and `STAGING_<ROLE>_TOTP` for each disposable seeded staff account. Use the uppercase role key with underscores, such as `GAME_VIEWER`. Accounts need a verified address and an already confirmed authenticator. The staff journeys reset these accounts' passwords before signing in.
- `STAGING_ACCESS_CLIENT_ID` and `STAGING_ACCESS_CLIENT_SECRET` are optional and must be set together when the two origins require Cloudflare Access.

Use a staging deployment with the Game role permissions and staff routes mounted, no live Game agents, and no accepted analytics baseline for the synthetic world. Browser traces, screenshots and videos are disabled. The suite records only guest statuses and staff route, navigation and filter results as attachments.

## Expected role and page matrix

A means allowed, U means the page shows unavailable Game evidence, and R means refused.

| Role | Staff home | Dashboard | Worlds | Nodes | Database | Player lookup | Audit | Analytics | Economy and Platform controls |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| game-admin | A | U | U | U | U | R | U | R | R |
| game-analyst | A | R | R | R | R | R | R | U | R |
| game-viewer | A | U | U | U | U | R | U | R | R |
| game-support | A | U | U | U | U | U | U | R | R |
| game-operator | A | U | U | U | U | R | U | R | R |
| game-master-senior | A | U | U | U | U | U | U | R | R |
| game-release | A | R | R | R | R | R | R | R | R |
| game-security | A | R | R | R | R | R | U | U | R |
| game-dba | A | R | R | R | U | R | R | R | R |

The pinned portal requires both Game analytics read and player analytics permissions for Game-role analytics access. Economy analytics requires Platform analytics permission. The operations pages enforce their grants before rendering.

## Historical staging observations

The source run encountered intermittent readiness and Mailpit errors, shared registration rate limits, and server errors on valid registration and password-reset submissions. Guest requests to staff paths on the public origin returned 404. The source run did not establish the authenticated role matrix. The matrix above follows the pinned portal's authorization checks. The navigation assertions also flag links offered to roles that cannot open the corresponding Player or Audit view.

This port was validated by listing the suite. No deployed browser journey was run as part of the port.
