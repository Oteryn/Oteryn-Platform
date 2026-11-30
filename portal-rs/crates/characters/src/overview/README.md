# Account overview

The overview at `/account` resolves its principal from the browser session.
`OTERYN_ACCOUNT_OVERVIEW_ENABLED=true` enables it for active accounts. Private
responses are excluded from caching and indexing.

The localized account display editor at `/{lang}/account/display` edits the
existing account display name and preferred language. The server rechecks the
verified account, current session and closure state in the save transaction.
It uses the standard browser CSRF middleware and the existing Identity field
validation and privacy event policy.

Website login recency comes from successful login events. The roster uses a
fresh LCFA cut and resolves world names by registry ID. An expired watermark
from the configured authority and current epoch remains visible in UTC while
the roster is withheld. Game level and vocation use the existing public profile
flag and require the same character ID, world ID and name as the private roster.

The host renders the newest verified Game login through the owner-only G-11
history reader. It requires the existing default-off progress and login history
read flags and a configured source. The default-off
`PANEL_PREMIUM_PAYMENTS` flag enables whole consumed Premium
days from the Store ledger. Missing or unqualified evidence and the undefined
loyalty title display Unavailable.

The wallet balance uses the existing independently flagged read.
The overview shows configured character limits as informational values. The
operator configuration and Game qualification requirements are listed in
[the GAP-10 product note](../../../../../docs/product/GAP-10_ACCOUNT_OVERVIEW.md).

The focused library tests use `PORTAL_TEST_DATABASE_URL` and isolated schemas.
