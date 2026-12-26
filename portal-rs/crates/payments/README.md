# Payments core

The crate serves account pages, native checkout and a signed provider webhook.
Construct the underlying `Payments` API with a database
pool, a `PaymentProvider`, an authoritative `AccountReader`, and `PaymentFlags`.
The default flag disables the API. Account lookup errors, unknown, ambiguous,
and restricted states deny access. Account IDs have no foreign key until the
accounts contract exists. Callers own authentication and authorization of this
internal API; account/auth crates must not depend on payments.

`create_intent` accepts positive integer minor units and a three-letter uppercase
currency. It returns a pending intent. The provider receives the UUIDv7 intent ID
as its stable creation key. The local test provider and the independently
configured Stripe adapter have separate qualification requirements.

For `TestProvider`, webhook signatures are raw 32-byte HMAC-SHA256 over the exact
JSON bytes. Supply a secret of at least 32 bytes from outside the repository.
`PaymentEvent` binds an event ID, intent ID, provider reference, amount, currency,
and target state. Payloads are limited to 64 KiB. Provider event IDs are unique
within a provider and have no repeated effects. Reusing an ID for a different
event is a provider contract violation. Signatures are verified before parsing.

Created intents can become pending, succeeded or failed. Pending intents can
succeed or fail. Verified reversals follow the native and browser rules below.
A successful event writes its receipt, invoice, new state and
`wallet.top_up` job in one transaction. The intent row lock serializes concurrent
events. The outbox key is the intent ID. `TopUpJob` documents the payload: intent
ID, account ID, amount in minor units and currency.

The portal worker registers `wallet.top_up` when `OTERYN_PAYMENTS_ENABLED=true`
and `OTERYN_WALLET_ENABLED=true`. Without both flags, queued jobs are retained.
The handler locks the payment intent, requires state `succeeded`, and checks
that the account, amount and currency match across the intent, job and linked
browser checkout. The coin quantity comes from the
immutable `store_web_topups` package snapshot. The handler uses the
payment intent ID as the wallet operation ID, with kind `top_up` and reason
`wallet-top-up:<intent_id>`. Redelivery uses the same identity and can credit
the intent only once. The credit and its `wallet.top_up.credited` audit entry
commit together.

## Player records and staff review

`PANEL_PREMIUM_PAYMENTS` mounts `/{lang}/panel/payments`, its `/statement` and
`/receipts/{id}` pages. A sandbox receipt snapshots the order, coin quantity
and native currency exponent alongside the original amount and issue time.
Older receipts use matching saved orders. Browser prices use Store currency
formatting. The owner can save the original sale with `?download=1`.
The page shows the current outcome separately. Tax documentation remains open.

With `OTERYN_SUPPORT_TICKETS`, the payment link opens the existing ticket form.
Only local references are prefilled. The message is editable and staff must
verify any claim against payment records. The resulting ticket tracks replies
and status. Opening a ticket does not request or approve a refund.

`OTERYN_NOTIFY_MONEY_EVENTS` enables the worker scan for test payment receipts,
failures, holds and refunds. The existing mail claim deduplicates both channels
per payment and outcome. A disabled SMTP worker leaves its job queued.
The scan includes eligible historical records.

Staff with `payments.reconcile` use `/admin/payment-review?queue=true` under
`OTERYN_PANEL_PAYMENTS_ENABLED` or the Commerce alias `/admin/commerce/reconcile`
under `OTERYN_ADMIN_COMMERCE` and `OTERYN_PAYMENTS_ENABLED`. Review records
the observed evidence. Staff approval authorizes dispatch. The worker uses
a stable refund key. A signed webhook proves a provider event. Payout
reconciliation separately compares provider records with local evidence.

Tests use isolated PostgreSQL schemas and the embedded workspace migrations.

## Native coin purchases (sandbox, phase A)

`coin`, `coin_store` and `coin_http` implement Game contract
OTERYN_COIN_PURCHASE_V1 under `/api/v1/native-account/coin-purchases`
(`catalogue`, `balance`, `orders`, `requests/{request_id}`) and the hosted
checkout page `/native-account/coin-checkout/{order_id}`. For the default-off sandbox, enable `PORTAL_COIN_PURCHASES_ENABLED=true` with
`OTERYN_ENV` set to `testing` or `preprod` and a valid `OTERYN_PUBLIC_ORIGIN`.
The same routes can serve independently configured Stripe checkout.
`PORTAL_COIN_PACKAGES` is a JSON package list; unset means no packages and a
malformed value keeps the feature off. Only `game:account-services` access
tokens name the payer; `game:ticket` tokens are refused, and the reverse holds.

An order consumes its single-use quote in the transaction that rechecks the
quote's expiry, owner, character, environment and the payer's eligibility.
Provider I/O happens after commit. An identical replay returns the current
order; a changed body for an existing `request_id` is 409. Only a verified
`TestProvider` webhook (signed in-process by the checkout page) marks an order
paid; in one transaction it writes the invoice receipt, credits the
payer's coin balance through the host's wallet ledger keyed by the intent ID (once), and bumps
the order revision. States never move backwards and `sandbox` is always true.
A payer no longer eligible when the verified payment arrives gets no coins:
the order is held in `processing` with `review_required` and code
`COIN_ORDER_REVIEW_REQUIRED` for manual handling. Every delivery, replays
included, must match the bound intent's amount, currency, provider reference
and payer; a replayed event ID with another payload is refused and changes
nothing. A wrong-scope token is 401, as on the existing game OAuth routes. A
signed-out checkout visit stores the exact checkout path as the post-login
return target (`oauth_return`), which the login hook accepts only in that form.
The generic `Payments::webhook` refuses coin intents.

## Native coin purchases: reversals and restrictions (phase B)

Under the same flag, a verified `refunded` or `chargeback` event (`CoinEvent`:
the `PaymentEvent` shape whose state may also be `chargeback`) reverses a
credited order once. In the event's transaction, with the intent, order and
wallet rows locked, the reversal recovers available coins up to the loss
through a keyed adjustment. Existing allocations and previous recovery count
towards the loss. The unpaid balance becomes debt. A held reversal sets
`review_required` and a purchase hold. The unique reversal and provider
event identities keep redelivery from repeating the debit. A chargeback
after a full refund changes only the state.
A reversal before any credit holds the order in `processing` for review and
fences a later payment, which is retained and credits nothing. A failed order
cannot be reversed.

With the sandbox coin feature and `OTERYN_ADMIN_PLAYERS=true`, staff with
verified MFA, `admin.access` and `payments.coin_hold.release` can submit
`release-coin-hold` from the player detail page with the hold ID and a reason.
The action removes the matching active hold, records it in
`coin_purchase_hold_releases` with the releasing staff member, reason and debt
still owed on that order, and writes the `players.coin_hold.released` audit entry
in the same transaction. On retry the staff service returns the recorded order
for the released hold ID. An unknown hold ID conflicts.
The outstanding debt remains recorded against the held reversal. Later wallet
credits repay it before adding to the spendable balance.

A payer is refused (409, audited as `coin_purchase.payment_refused`) at order
creation, checkout and sandbox payment, before any provider call or credit,
when the account is not active, unverified, under the email-change lock, has a
pending termination, an effective restriction or suspension sanction, or a coin
purchase hold. A verified payment for such a payer is held without coins
(`coin_purchase.payment_held`). A changed body for an existing `request_id` is
409 and audited (`coin_purchase.request_replay_refused`); a refused provider
event (changed payload for a known event ID, or a binding mismatch) is audited
after rollback (`coin_purchase.event_replay_refused` / `coin_purchase.event_refused`).
The signed sandbox reversal endpoint accepts full reversals. The separate
refund policy can book eligible unspent coins from an exact purchase lot.

`POST /api/v1/payments/provider-webhook` requires sandbox checkout configuration
and `PORTAL_PAYMENTS_PROVIDER_WEBHOOK_ENABLED=true` for test deliveries.
Use `PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET` and optionally
`PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET_PREVIOUS` during rotation. Each must
be 32–1024 bytes. Remove the previous value after the overlap. Invalid settings
disable the sandbox receiver. Stripe settlement has independent configuration
on the same path. See [qualification](PAYMENT_PROVIDER_QUALIFICATION.md).

Quote issuance is serialized per payer across character contexts. The allowance
is 100 retained unused/recent quotes per rolling hour; consumption never frees
that hourly allowance. Quotes backing awaiting-payment or processing orders
continue counting after the hour. Order allocation independently caps those
unpaid states at 100 under the same payer lock. Identical request replays remain
available without allocating quotes, orders, or payment intents.

`GET /api/v1/native-account/coin-purchases/orders` returns the same recent-order
array as the catalogue's `recent_orders` field (up to 20, newest first). It
requires a `game:account-services` bearer token and accepts no query parameters.
If the catalogue returns 503 at the quote cap, use this read to recover the
request ID for an existing order and look it up through `requests/{request_id}`.

## Browser test bank

The Store test bank uses `POST /__test/payments/webhook`. Before coin delivery,
a verified browser reversal locks the same intent as the delivery worker and
prevents later credit. After delivery, the test provider in `testing` with
`OTERYN_SHOP_TEST_PAYMENTS_ENABLED` and `OTERYN_WALLET_ENABLED` can reverse
a verified credit. The original entry stays intact. A separate reversal
recovers spendable coins and records any shortfall as debt. Without that
configuration the delivered reversal is refused. A refund with no browser
checkout is refused by the generic handler. The staff refund path has separate
eligibility and approval checks.
