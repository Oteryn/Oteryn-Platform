# Support tickets (T33)

The player and staff ticket routes are disabled by default. Enable them with
`OTERYN_SUPPORT_TICKETS=true`. Enabled startup requires
`OTERYN_NOTIFY_UNSUBSCRIBE_KEY` (at least 32 bytes) and
`OTERYN_NOTIFY_UNSUBSCRIBE_URL` (HTTPS), passed to the notification crate's
public configuration API. Never commit these values.
Set `OTERYN_PUBLIC_ORIGIN` to the browser origin for CSRF validation.
The configured per-account open limit is 10.

Player routes under `/{lang}/support/tickets` (`pl` and `en`) list and create
tickets at the base path, serve the creation form at `GET /create`, and show a
ticket at `GET /{id}`. Signed-in owners can post replies at `POST /{id}/reply`,
mark tickets read at `POST /{id}/read`, and change status at `PUT /{id}/status`
or `POST /{id}/status`. Player mutations require session CSRF validation.

Localized staff routes under `/{lang}/admin/support/tickets` list and show
tickets and expose the same reply and status methods. Both localized route
sets also support screenshot upload at `POST /{id}/attachments` and private
retrieval at `GET /{id}/attachments/{attachment}`. The staff queue at
`/admin/support/tickets` lists tickets and serves detail at `GET /{id}`, with
replies, internal notes and status changes submitted to `POST /{id}`.

Both staff route sets use the configured admin guard. Staff access requires
`OTERYN_ADMIN_PANEL=true`, a request to `OTERYN_ADMIN_HOST`, and a valid
server-side browser session for an active, verified account with MFA satisfied.
`PortalIdentity` resolves the actor from that session. RBAC requires both
`admin.access` and `support.tickets.manage` (`ManageSupportTickets`). Staff
mutations require session CSRF validation for the admin origin.

Creation request keys are UUIDs. Replaying a key returns the original ticket,
matching the existing application. Ticket and message IDs are UUIDv7 as required
by the Rust plan. Subjects allow 160 Unicode characters and messages allow 8000.

Creation and reopening lock the owner's account before checking the open count.
Replies and status changes lock the ticket and check its version. Reopening
also consumes capacity, closing a limit bypass in the older implementation.
Only `resolved` and `closed` stop counting toward the open limit. Unknown account,
locale or ticket state denies. Player access is restricted to the owner, and
internal messages never appear in player results or notifications.

Public staff replies and staff status changes enqueue localized notifications
through `oteryn-notify`, in the same transaction as the mutation and audit.
Notification refusal rolls back the entire mutation. Internal notes never
notify. Notification delivery and preference handling belong to T36.

The worker schedules `cleanup.support-tickets` hourly whether or not
`OTERYN_SUPPORT_TICKETS` is enabled. Each run deletes up to 1,000 `resolved` or
`closed` tickets whose closure was more than 180 days ago. Their messages and
screenshots are deleted with them.

Run `cargo test -p oteryn-support` with `PORTAL_TEST_DATABASE_URL` pointing to a
local PostgreSQL 18.6 test database. Each database test creates and drops its own
schema. Without the variable, database tests print a skip notice.
