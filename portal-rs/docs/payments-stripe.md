# Stripe Checkout setup

Keep `OTERYN_STRIPE_ENABLED` unset or false until the owner authorizes real
payments. Apply the portal migrations before enabling the provider.

1. In the Stripe Dashboard, enable cards, BLIK and Przelewy24 for the portal's
   Stripe account. Configure the following snapshot events on an HTTPS webhook
   endpoint at `https://oteryn.com/api/v1/payments/provider-webhook`:

   - `checkout.session.completed`
   - `checkout.session.async_payment_succeeded`
   - `checkout.session.async_payment_failed`
   - `checkout.session.expired`
   - `charge.succeeded`
   - `charge.captured`
   - `charge.refunded`
   - `charge.dispute.created`
   - `charge.dispute.closed`
   - `charge.dispute.updated`
   - `charge.dispute.funds_withdrawn`
   - `charge.dispute.funds_reinstated`

2. Mount the owner's two secret files read-only, readable by the portal process.
   For example, set `OTERYN_STRIPE_SECRET_KEY_FILE=/run/secrets/stripe_secret_key`
   and `OTERYN_STRIPE_WEBHOOK_SECRET_FILE=/run/secrets/stripe_webhook_secret`.
   Put the API secret key in the first file and the Dashboard endpoint's
   `whsec_` signing secret in the second. Use one value per file. A restricted
   API key needs permission to retrieve the Stripe account, read and write Checkout
   Sessions, and read charges, refunds, disputes, payouts and balance transactions
   for reconciliation.
   Enable Refund write access when provider-initiated refunds are enabled.
   Restart the web and worker processes after replacing the files.
3. Set `OTERYN_STRIPE_MERCHANT_ACCOUNT` to the exact `acct_…` identifier
   returned by Stripe's Account API for the configured API key. Set
   `OTERYN_PUBLIC_ORIGIN=https://oteryn.com` in production. Use
   `PORTAL_COIN_PACKAGES` for the existing offers with PLN, exponent 2, and
   integer minor-unit prices. `OTERYN_ENV=production` requires a live key and
   accepts live webhook events. Testing and preprod require matching Stripe
   test credentials and test events. The existing sandbox takes precedence when
   enabled in either environment. Its account-only browser checkout stays scoped
   to that sandbox.
4. In both the web and worker processes, set `OTERYN_PAYMENTS_ENABLED=true`
   and `OTERYN_COIN_MATURITY_ENABLED=true`. After owner approval, set
   `OTERYN_STRIPE_ENABLED=true` and restart both processes. Missing or invalid
   Stripe configuration leaves its purchase and webhook services unavailable.
   For staff reconciliation, enable the dedicated admin host with
   `OTERYN_ADMIN_PANEL=true` and `OTERYN_ADMIN_COMMERCE=true`, and use an
   authorized staff account.
5. Qualify the configured endpoint in test mode before enabling live payments.
   Complete a hosted test purchase and check Stripe's endpoint delivery history
   for a successful `charge.succeeded` delivery to the exact URL above. Verify
   that the endpoint subscriptions include `charge.captured` and check delivery
   of that event with a captured test charge in the dedicated test account.
   For the purchase, check `stripe_verified_events` for the event ID and verify
   that the order has a receipt backed by one wallet credit and a maturity lot.
   A 202 means the event is queued and still needs the worker to resolve it.
   Browser success and cancel only display the portal's order status.

Quote and unpaid-order allowances apply to the selected provider environment
and Stripe merchant. Orders from a previous scope stay in purchase history.

## Reconciliation

- A checkout timeout leaves the payment outcome unknown. Reopening the same
  portal checkout retries with the same operation key for up to 23 hours from
  the first attempt. A verified session event, including expiry, can reconcile
  a lost response. If an older attempt is still unknown, inspect the Dashboard
  using the purchase ID in the Checkout Session's metadata or client reference
  before retrying the purchase.
- Watch Dashboard deliveries and the `stripe_events` outcomes. Identical
  deliveries are acknowledged without a second effect. An early refund or
  dispute whose PaymentIntent is still unbound is queued in the verified inbox.
  Use a Stripe account dedicated to portal Checkout so unrelated charges
  do not produce unresolved deliveries.
- Amount or currency mismatches and partial refunds or disputes require review.
  The portal's existing reversal operates on a full purchase only. An opened
  chargeback and a lost closure use that existing reversal, once per purchase.
  A won closure is audited for review and suppresses a late opening of the same
  dispute. If a reversal already occurred, staff must reconcile the recovered
  funds because the existing purchase flow has no automatic reinstatement.
- Keep the configured endpoint active while outstanding sessions, refunds, or
  disputes still need processing. Turning off a required flag stops Stripe
  checkout, webhook intake and worker processing. Restore the same account and
  environment configuration, then resume deliveries. The worker rechecks
  reviewed capture and Checkout evidence when their bindings become available.
