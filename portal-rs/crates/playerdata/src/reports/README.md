# Weekly reports and private annotations

`Reports` is the T82 service. `http::router` accepts an explicitly supplied service.
The binary mounts `http::configured_router`, which uses the private G-9 source
and defaults to disabled. Report and annotation authority comes from private
journal evidence and current Platform ownership fences.

## Source and delivery

A weekly snapshot must prove current account privacy, authoritative transfer cut,
restore fences, retention and coverage of the requested interval, including
known-empty intervals. The source must fence response publication at an
ownership or privacy change. G-9 proves a revision prefix. Its timestamps carry
no ordering guarantee and it has no time watermark. With the configured adapter,
HTML shows the localized unavailable page and a link to private weekly notes,
and downloads return 503. Session and character annotations still use current
ownership, restore, retention and session completeness checks.

The weekly worker schedules reference-only email for a completed, proven week.
It requires both flags, a report opt-in and the optional News preference. It
deduplicates account/week in the same transaction as the outbox job. Delivery
rechecks weekly evidence and holds the current verified address and both
consents through the bounded SMTP handoff under a live outbox claim. Weekly
SMTP jobs allow one attempt because SMTP can accept mail without returning an
acknowledgement. An interrupted attempt can leave the report email undelivered.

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

## Scheduled delivery

The configured SMTP worker rechecks report and News consent before recording its
handoff. Source and storage failures before handoff use the outbox retry budget.
Once the worker has durably recorded the start of a handoff, it will never
automatically submit that account/week again. If SMTP or the worker loses the
acknowledgment, the outbox records an unconfirmed handoff for investigation.
This also covers an interruption between recording the handoff and calling SMTP.
The migration treats attempts made by the old worker as unconfirmed. Drain old
weekly-email workers before migration so they cannot claim work during the cutover.

## Browser surface

Both `pl` and `en` expose `/account/journal/reports`. The optional `week` Unix
second timestamp defaults to the most recent closed UTC week. `format=json`
downloads the report. `format=csv` with `dataset=sessions` or `dataset=drops`
selects a CSV. Unknown formats deny.
`reports/notes?kind=session|character&id=<uuid7>` reads or updates a plain-text
annotation; POST requires the current session CSRF token, and empty text deletes.
`reports/notes/export` downloads authorized notes. `reports/email` updates the
report opt-in through CSRF-protected POST. Only an active verified account with a
current browser session can use the surface. All responses are private/no-store.
Foreign targets return 404 and malformed or excessive notes return 422. Note
and preference forms carry an edit revision. A newer accepted edit invalidates
older forms for that account and editor, including a note cleared in another tab.
A stale revision returns 409.

The annotation tables cascade on account erasure. A journal adapter must suppress
expired/deleted targets immediately and coordinate annotation payload purging with
its retention job before activation.
