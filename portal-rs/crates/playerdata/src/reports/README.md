# Weekly reports and private annotations

`OTERYN_JOURNAL_REPORTS_ENABLED=true` enables the owner report routes. The
configured source reads the retained G-9 prefix for the configured authority.
It checks current ownership, erasure, restore, retention and session completeness.
G-9 revisions have no time watermark. HTML labels the report as partial, JSON
carries `complete: false`, and both CSV datasets use a `partial_prefix` column.
Unavailable coverage without visible sessions produces an unavailable page.

The weekly email worker requires `OTERYN_JOURNAL_WEEKLY_EMAIL_DELIVERY=smtp`, an
active verified account, a report opt-in, News email consent and a source that
proves the complete week. It rechecks those conditions on delivery. The outbox
contains only an account/week reference. The email links to the selected week
through localized sign-in. A database reservation permits one SMTP attempt per
account and week. A crash or ambiguous reply after reservation can lose a
message. Lease expiry and worker restart cannot automatically send it again.

The owner can manage weekly email consent on the unavailable report page.
Turning off SMTP delivery leaves withdrawal available for existing opt-ins.
The report, download and note routes keep their owner scope.

## Conservative contract decisions

- The user-provided G-9 revision-2 interpretation applies: journal sessions run
  from game entry to durable logout; `character_revision` replaces the old field.
  Hunting areas and the 15-minute no-kill boundary describe segments, not sessions.
- Reports select sessions by durable end time in a completed UTC Monday-to-Monday
  week. A session is never split between reports. Drops are selected through those
  sessions, including occurrences before the week boundary. Drop quantities are
  not added to loot a second time. Incomplete sessions deny the whole report.
- G-9's proposed 90-day bound is stricter than the plan's 365-day detail retention;
  out-of-window requests deny. The adapter must apply record-level expiry, deletion
  and replay fences. An unknown transfer cut denies both possible owners.
- G-10 inventories/trades and G-11 progress are separate families and cannot be
  used to infer sessions, drops, current item possession or report completeness.
- Staff authority, public sharing, monetary valuation and game commands confer no
  report access. The service issues no game commands and makes no profit claims.
- Session totals use exact integers. JSON experience, quantities and character
  revisions are decimal strings. Zero hunting duration is valid and no rate is
  invented. CSV uses CRLF, quotes all cells and neutralizes formula-leading cells.

## Browser surface

Both `pl` and `en` expose `/account/journal/reports` with an optional `week` Unix
second timestamp. The default is the most recent closed UTC week. `format=json`
downloads the report. `format=csv` with `dataset=sessions` or `dataset=drops`
selects a CSV. Unknown formats deny.
`reports/notes?kind=session|character&id=<uuid7>` reads or updates a plain-text
annotation; POST requires the current session CSRF token, and empty text deletes.
`reports/notes/export` downloads authorized notes. `reports/email` updates the
report opt-in through CSRF-protected POST. Only an active verified account with a
current browser session can use the surface. All responses are private/no-store.
Foreign targets return 404 and malformed or excessive notes return 422.

The annotation tables cascade on account erasure. A journal adapter must suppress
expired/deleted targets immediately and coordinate annotation payload purging with
its retention job.
