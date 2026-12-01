# Weekly reports and private annotations

`OTERYN_JOURNAL_REPORTS_ENABLED=true` enables the authenticated report surface.
The configured G-9 adapter authorizes annotations against retained sessions. G-9
revision 3 proves a revision prefix but supplies no evidence that seals a UTC
week. The report page and downloads therefore return unavailable with this
adapter. A qualified `JournalSource` must prove coverage of the requested interval
under current privacy, ownership, restore and retention fences.

## Delivery and retention

`OTERYN_JOURNAL_WEEKLY_EMAIL_DELIVERY=smtp` also enables the worker schedule and
delivery. Scheduling requires a complete report. Delivery rechecks report
availability, the verified account and both the report and News preferences.
A source outage defers a pending delivery. Before SMTP, the worker commits a
handoff marker under the live outbox claim. An uncertain SMTP result or process
crash after that point can leave an email unsent. A later claim never resubmits
that handoff. The email contains only a sign-in link.

Weekly notes are independent of G-9. Journal opt-out erases versions saved on
or before the erasure request. Edits and new notes saved after that request
survive the worker. Older notes with no stored edit timestamp are eligible for
a pending erasure. Account closure still erases the notes.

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

## Browser surface

Both `pl` and `en` expose `/account/journal/reports` with a required `week` Unix
second timestamp. `format=json` downloads the report; `format=csv` with
`dataset=sessions` or `dataset=drops` selects a CSV. Unknown formats deny.
`reports/notes?kind=session|character&id=<uuid7>` reads or updates a plain-text
annotation; POST requires the current session CSRF token, and empty text deletes.
`reports/notes/export` downloads authorized notes. `reports/email` updates the
report opt-in through CSRF-protected POST with the revision from the form.
An intervening consent submission makes an older revision return HTTP 409. Only an active verified account with a
current browser session can use the surface. All responses are private/no-store.
Foreign targets return 404 and malformed or excessive notes return 422.

The annotation tables cascade on account erasure. A journal adapter must suppress
expired/deleted targets immediately and coordinate annotation payload purging with
its retention job before activation.
