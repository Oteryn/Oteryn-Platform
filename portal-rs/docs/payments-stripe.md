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
   - `charge.dispute.updated`
   - `charge.dispute.closed`
   - `charge.dispute.funds_withdrawn`
   - `charge.dispute.funds_reinstated`

   Follow the [Stripe evidence and recovery rehearsal](../crates/payments/PAYMENT_PROVIDER_QUALIFICATION.md#stripe-evidence-and-recovery-rehearsal).
   Checkout completion needs matching charge capture evidence before it can
   credit the wallet.

2. Mount the owner's two secret files read-only, readable by the portal process.
   For example, set `OTERYN_STRIPE_SECRET_KEY_FILE=/run/secrets/stripe_secret_key`
   and `OTERYN_STRIPE_WEBHOOK_SECRET_FILE=/run/secrets/stripe_webhook_secret`.
   Put the API secret key in the first file and the Dashboard endpoint's
   `whsec_` signing secret in the second. Use one value per file. A restricted
   API key needs Checkout Session read/write access and read access to the
   account, charges, refunds, disputes, payouts, and balance transactions.
   Voluntary refund dispatch also needs Refunds write access. Restart the
   portal and worker after replacing the files.
3. Set `OTERYN_PUBLIC_ORIGIN=https://oteryn.com` in production. Use
   `PORTAL_COIN_PACKAGES` for the existing offers with PLN, exponent 2, and
   integer minor-unit prices. `OTERYN_ENV=production` requires a live key and
   accepts live webhook events. Set `OTERYN_STRIPE_MERCHANT_ACCOUNT` to the
   `acct_…` ID of the account that owns the key and webhook endpoint. Testing
   and preprod require matching Stripe test credentials and test events. The existing sandbox takes precedence when
   enabled in either environment. Its account-only browser checkout stays scoped
   to that sandbox.
4. Set `OTERYN_STRIPE_MERCHANT_ACCOUNT` to the exact Stripe account ID and configure
   `OTERYN_COIN_MATURITY_METHOD_HOLDS` as described in the rehearsal. Set
`OTERYN_COIN_MATURITY_ENABLED=true` and `OTERYN_PAYMENTS_ENABLED=true`
   in the portal and worker. Configure `OTERYN_ADMIN_COMMERCE=true` where staff
   use the reconciliation panel. After owner approval, set
   `OTERYN_STRIPE_ENABLED=true` and restart the portal and worker.
   The native coin order URL leads to Stripe Checkout after payer sign-in.
   Success and cancel return to the portal's order status. Wallet credit and
   maturity follow the verified capture evidence. The maturity policy uses
   `stripe:checkout` with the existing hold configuration and no trust shortcut.
5. Before live rollout, complete a test-mode Checkout against the configured
   endpoint. In Stripe Dashboard deliver and verify the matching
   `checkout.session.completed` and `charge.succeeded` events. For a separate
   authorization and capture, verify `charge.captured` delivery too. Check the
   event IDs in `stripe_verified_events`, the matching `stripe_capture_evidence`
   row, and a single wallet credit for the purchase.

## Reconciliation

- A checkout timeout leaves the payment outcome unknown. Reopening the same
  portal checkout retries with the same operation key for up to 23 hours from
  the first attempt. A verified session event, including expiry, can reconcile
  a lost response. If an older attempt is still unknown, inspect the Dashboard
  using the purchase ID in the Checkout Session's metadata or client reference
  before retrying the purchase.
- Watch Dashboard deliveries and the `stripe_events` outcomes. Identical
  deliveries are acknowledged without a second effect. An early refund or
  dispute whose PaymentIntent is still unbound gets a retryable response.
  Use a Stripe account dedicated to portal Checkout so unrelated charges
  do not produce unresolved deliveries.
- Review amount or currency mismatches and overlapping provider movements
  whose principal cannot be verified. An open dispute blocks new voluntary
  refund bookings for that capture. With
  `OTERYN_STRIPE_DISPUTE_REINSTATEMENT_ENABLED` enabled (off by default),
  a verified win can retire the matching pre-credit loss or compensate an
  eligible recorded dispute clawback, without reversing a separate refund.
  Staff retain the existing authority to review and release purchase holds.
- Keep the configured endpoint active while outstanding sessions, refunds, or
  disputes still need processing. Disabling the Stripe flag stops both Checkout
  and Stripe webhook intake. Resume deliveries after restoring configuration.

- Dead Stripe refund jobs check authenticated refund evidence first. An
  unconfirmed attempt can replay with its original key and parameters during
  the original 23-hour window while refunds are enabled. After that window,
  a dead job with `Stripe refund unconfirmed after idempotency window` in
  `last_error` still holds the booking. Preserve the original request and
  inspect the provider's refund history and request logs before disposition.
