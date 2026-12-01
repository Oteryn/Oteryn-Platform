# Weekly reports and private annotations

`Reports` is the T82 service. The configured router enables gameplay reports
only with `OTERYN_JOURNAL_REPORTS_ENABLED=true`. It reads the private G-9 journal
for `PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY`, under the current ownership,
restore, erasure and retention fences. Source outages and missing coverage show
the unavailable page and its link to private weekly notes.

## Weekly email

Set `OTERYN_JOURNAL_WEEKLY_EMAIL_DELIVERY=smtp` to run the weekly email worker
with the Reports flag enabled. It requires report opt-in and News email consent.
Owners can manage report consent even when coverage is unavailable. The worker
reserves the account/week with its reference-only job, checks coverage, and
rechecks both consents before committing the SMTP handoff. Pre-handoff
availability failures defer the job. The worker skips expired reports and
accounts without active consent.

Stop older weekly workers before applying migration `20261215001440`. Keep
weekly email disabled if rolling back to an older worker.
The migration preserves never-claimed jobs and marks older handoffs of unknown
outcome as uncertain. The worker persists uncertainty before contacting SMTP
and records confirmed acceptance after SMTP replies. A process failure between
those writes can leave the email unsent or unconfirmed. A retry does not send it
again. After restoring a PostgreSQL snapshot that could predate handoff records,
keep weekly email disabled until the affected reservations have been reconciled
with the mail system.

## Private exports

T09 has no section-provider registry. `export_notes` is the composition seam for
its owner-scoped export; `weekly` provides retained session/drop projections.
The dedicated journal download routes work through the same service and source.
The coordinator must connect the section to T09 when an extension API exists;
this task does not edit identity implementation files.

## Conservative contract decisions

- The user-provided G-9 revision-2 interpretation applies: journal sessions run
  from game entry to durable logout; `character_revision` replaces the old field.
  Hunting areas and the 15-minute no-kill boundary describe segments, not sessions.
- Reports select sessions by durable end time in a completed UTC Monday-to-Monday
  week. A session is never split between reports. Drops are selected through those
  sessions, including occurrences before the week boundary. Drop quantities are
  not added to loot a second time. Reports include solo sessions only, and omit
  party and mixed sessions as a whole. An unresolved session that could belong
  to the selected week makes the report unavailable. Unseen stream revisions
  remain a coverage gap because G-9 has no event-time watermark.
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
second timestamp that defaults to the last closed week. `format=json` downloads
the report. `format=csv` with
`dataset=sessions` or `dataset=drops` selects a CSV. Unknown formats deny.
`reports/notes?kind=session|character&id=<uuid7>` reads or updates a plain-text
annotation; POST requires the current session CSRF token, and empty text deletes.
`reports/notes/export` downloads authorized notes. `reports/email` updates the
report opt-in through CSRF-protected POST. Only an active verified account with a
current browser session can use the surface. All responses are private/no-store.
Foreign targets return 404 and malformed or excessive notes return 422.

The annotation tables cascade on account erasure. A journal adapter must suppress
expired/deleted targets immediately and coordinate annotation payload purging with
its retention job before activation.
