shop = Shop
coins = Top up coins
history = Balance and history
transfer = Transfer coins
skip = Skip to content
available = Available coins
reserved = Reserved coins
price = Price in coins
quantity = Quantity
character = Your character ID
world = World ID
recipient = Recipient account ID
amount = Amount of coins
submit = Confirm
confirm = Check the recipient, quantity and price before confirming. Retrying this form uses the same operation key.
unavailable = This operation is unavailable. No success has been confirmed.
empty = No entries.
next = Older entries
date = Date (UTC)
delta = Available / reserved change
operation = Operation reference
invalid = Check the submitted values.
denied = This operation is not permitted or the balance is insufficient.
conflict = The quote changed or the operation key was already used. Reload before trying again.
limited = Too many attempts. Please try again later.
pending = Payment pending. Coins are credited only after verified settlement. Payment reference:

checkout = Test bank
package = Package
test-banner = TEST MODE – no real money is charged
test-pay = Pay (test)
test-retry-delivery = Retry coin credit
test-reject = Reject payment
test-cancel = Cancel
checkout-pending = Choose a test payment result.
checkout-awaiting-payment = Test payment pending.
checkout-succeeded = Payment accepted; funds will be credited after processing.
checkout-failed = Payment rejected or cancelled. No coins were credited.
checkout-refunded = Payment refunded.
checkout-chargeback = Payment reversed by chargeback.
checkout-credited = Payment accepted; coins have been credited.

coins-label = Coins
payment-amount = Amount
own-transfer-label = Your transfer ID
transfer-hint = Ask the recipient to give you their transfer ID.
top-up-hint = You will be redirected to payment. Resubmitting this form will not result in a duplicate payment.
buy = Buy
coin-count = { $count } { $count ->
    [one] coin
   *[other] coins
    }

offer-filter = Offer identifier
offer-filter-hint = Enter all or part of an offer identifier, or leave it blank to see all offers.
apply-filter = Filter offers
offer-results = { $count ->
    [one] { $count } matching offer.
   *[other] { $count } matching offers.
}
history-store-purchase = Store purchase
history-store-reversal = Store refund
history-transfer = Coin transfer
history-reserve = Coins reserved
history-settlement = Coin market settlement
history-release = Coin reservation released
delivery-reference = Game delivery reference
delivery-pending = Awaiting Game delivery
delivery-claim-pending = Awaiting Game claim
delivery-reopened = Awaiting Game reconciliation after restore
delivery-delivered = Game delivery confirmed
delivery-claimed = Game claim confirmed
delivery-revoked = Delivery revoked
delivery-refunded = Refused by Game, purchase cancelled
delivery-reclaimed = Delivery reclaimed
delivery-review = Delivery requires support review
delivery-partial = Delivery partially reversed
game-gold = Game gold settlement

outgoing-frozen = Outgoing coins are frozen on this account. Contact support for help.
outgoing-held = Outgoing coins are on hold until { $until }.

wallet-transferable = Transferable
wallet-pending = Pending
wallet-next-maturity = Next maturity
transferable-immediately = Transferable immediately
transferable-on = Transferable on { $date }
insufficient-funds = Insufficient funds.
maturity-refusal = You have { $transferable } transferable now. The requested amount will be transferable on { $date } if your balance and holds stay the same.
wallet-store-spendable = Spendable in the Store
checkout-credited-transferable = Transferable since { $date }

op-confirm-title = Confirm coin operation
op-confirm-detail = { $amount } coins · Recipient { $recipient }
op-email-code = Enter the code sent to your verified email address
op-totp-code = Enter the code from your authenticator
op-invalid-code = The code was refused. Check the current code and try again.
op-confirm-submit = Confirm
gift-code-redeemed = Gift code redeemed.
gift-code-refused = The gift code could not be redeemed.

redemption-history = Code redemption history
redemption-history-empty = No code redemptions.
redemption-coins = Oteryn Coins
redemption-premium-days = Premium days
redemption-items = Items
redemption-granted = Granted
history-top-up = Coins added
history-reward = Reward
history-staff-grant = Coins granted by staff
history-capture = Reserved coins spent
history-debt-settlement = Coin debt repayment
history-pass-purchase = Pass purchase
history-card-set-purchase = Card set purchase
history-transfer-reversal = Transfer reversed
history-market-reversal = Market trade reversed
history-adjustment = Balance adjustment
history-payment-reversal = Coins taken back after a payment reversal
history-seller-reversal = Bazaar sale proceeds taken back
history-promotion = Bazaar listing promotion
history-deposit = Bazaar listing deposit
history-deposit-return = Bazaar deposit returned
history-restored = Coins returned after a dispute
history-refund = Coins exchanged for a refund
history-refund-return = Coins returned after a declined refund
history-statement = Payment and coin statement
history-purchase-return = Coins returned for a purchase
