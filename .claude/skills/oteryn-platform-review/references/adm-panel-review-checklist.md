# ADM panel review checklist (13 classes)

MANDATORY for every ADM2 (server panel) package. The panel is the only
server control surface, so every ADM2 PR is a risk class: area runs, holistic and astra
(`review-burst.md`). For each class every run lists EVERY instance:
`class | path | file:line | test (or NONE) | INTRODUCED/PRE-EXISTING | verdict`.
A P1 is any reachable bypass of classes 1-8 or 11.

1. AuthZ on every route and action, checked server-side in each handler, including JSON/HTMX endpoints and background jobs. No lower-role access. Unknown actions are denied by default.
2. Four eyes: the requester is never the approver, enforced server-side. The approval is bound to the exact action, arguments, target (world/channel/node) and preview digest. A changed action, target or verb invalidates it. An approval is single-use and expires.
3. The risk tier comes from the contract (ADM-01/ADM-03 catalog). The UI or delegation never lowers it. R3/R4 require step-up (sudo/MFA), a distinct approver, a preview and target confirmation.
4. Scheduled commands: the approval is revalidated at execution. A changed state or preview requires a new preview and a new approval. A cancelled command cannot fire.
5. Idempotency and replay: every command has an idempotency key, a retry cannot run it twice, and stored receipts replay without running it again.
6. Fail closed: an agent that is down, stale or unknown, or a Game 503, gives a refusal with a clear UI state. Never assumed success, never a silent fallback.
7. Audit: every sensitive view and every command is appended to the audit log. Audit rows cannot be edited or deleted from the panel.
8. Privacy (D3): IP/device data is visible only to the dedicated role and stays masked until a case is open. Every unmask is audited. Watchlist entries need a reason and an expiry, both enforced.
9. Rules (D4): new rules start in shadow/count-only mode. No automatic punishment anywhere in the code path.
10. Web security: CSRF on every mutation, no secrets in templates or logs, output escaping, rate limits on step-up.
11. Boundary: no direct Game DB access, only ADM commands and normalized feeds. Wire shapes match the frozen ADM-01/ADM-03 schemas and vectors byte for byte (`docs/contracts` fixtures).
12. Migrations: sorted after main's latest version, idempotent, no destructive change to existing data, with a rollback note.
13. Tests: each class has a NEGATIVE test that would fail without the guard: wrong role, same approver, expired or used approval, changed target, agent down.
