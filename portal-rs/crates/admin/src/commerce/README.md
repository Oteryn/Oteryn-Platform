# Staff commerce

`router` composes the T10b staff host/session/CSRF/MFA guard with the commerce
service. `LedgerEffects` calls the public T26 `adjust_in` and T27 `mutate_in`
APIs in the same transaction as the staff operation and audit. The caller supplies
transactional account authority and wallet audit adapters. Unknown authority
must deny. Account status and permission checks are repeated for approvals;
role writers and commerce share T10's advisory lock.

All flags default off. The environment-mounted route additionally requires
`OTERYN_ADMIN_COMMERCE=true`; the domain switches are
`OTERYN_PREMIUM_ENABLED`, `OTERYN_WALLET_ENABLED`, `OTERYN_PAYMENTS_ENABLED`,
and `OTERYN_REFUNDS_ENABLED`. Exact `true` is the only enabled value.
The configured route uses current staff identity and the premium/wallet domain
ledgers. Transactional account and permission adapters recheck authority;
enabling flags alone grants no identity or monetary authority.

The staff page is `/admin/commerce`. Grants accept 1–366 days, adjustments a
nonzero integer within ±1,000,000,000, and reasons 10–500 trimmed characters.
Targets and request keys are RFC 4122 UUIDv7 identifiers. Reasons are persisted
only as SHA-256 hashes. Idempotency binds actor, target, command and reason hash.
Reusing a key with another payload refuses the request. No approved correction
threshold exists, so **every correction** requires a different staff member.
Refunds and premium grants always require a different staff member; a grant is
refused at submit when the target cannot hold value and is checked again at
approval, which applies it from the stored reason hash. Revocation applies
directly. The approval queue presents the immutable target and requested amount
or days. Approval never trusts submitted
amounts or actor identifiers.

`PaymentActions` is the narrow T31 integration seam. The included
`TestPaymentAdapter` is exclusively for deterministic non-production use with
T31's `TestProvider`. Reconciliation records
`reviewed_no_payment_state_change`, matching Laravel's resolution contract;
it does not manufacture payment settlement. Only full refunds are supported.
Approval requires a bound browser top-up or sandbox purchase with a usable
signed settlement receiver. Approved refunds atomically persist an intent-scoped
unique refund and enqueue `commerce.refund`. `RefundDelivery` validates the
outbox payload and rechecks the binding, receiver, account, currency, amount
and eligible state before calling the provider with its stable per-intent
refund identity. A short transaction claims
the row (`pending` to `refunding`, fresh attempt id); the provider call runs
outside any transaction, and a second short transaction records the reference
only while that attempt still owns the claim. A live claim makes other workers
retry later; one older than `REFUND_CLAIM_STALE_AFTER` is re-claimed, and a
provider error releases it, so a crash can retry the provider's idempotent
request. A failure on the job's last attempt (`REFUND_MAX_ATTEMPTS`) logs at
error level with the row's state and attempt id; reconciling such rows is issue
#1922. The binary registers
`Registry::commerce_refunds` when commerce and refunds are enabled and a provider
is configured. A verified event on the bound receiver settles the payment.
The commerce worker records provider dispatch only.

Database tests use `PORTAL_TEST_DATABASE_URL`, create isolated schemas and print
a skip notice when the variable is absent. They cover real ledger effects,
idempotency, four eyes, concurrency, changed balance, revoked permissions,
unknown targets, refunds without fabricated settlement, localized SSR and CSRF.

Outside production, `OTERYN_PAYMENTS_ENABLED=true` and
`OTERYN_COMMERCE_TEST_PROVIDER_KEY_FILE` (a custodied test-provider HMAC key file)
configure the same adapter for HTTP and worker processes. Give both processes
the receiver configuration. Browser settlement uses the testing shop payment
flags and signing key. Sandbox settlement uses enabled native coin purchases and
a configured signed provider webhook.
