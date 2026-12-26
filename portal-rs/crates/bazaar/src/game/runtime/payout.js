const payout = document.getElementById("payout");
const form = payout.form;
function showPayout() {
    const fields = form.elements;
    const gold = fields.currency.value === "GOLD" ||
        (fields.currency.value === "PAIR" && fields.kind.value.endsWith("-gold"));
    const price = fields.starting_bid.value;
    const labels = payout.dataset;
    if (!price) {
        payout.value = "";
        return;
    }
    if (!/^0*\d{1,12}$/.test(price) || BigInt(price) < (gold ? 2n : 1n)) {
        payout.value = labels.invalid;
        return;
    }
    const gross = BigInt(price);
    // Game rounds the Gold fee up. Coin settlements round down.
    const fee = gold ? (gross + 39n) / 40n : gross / 10n;
    const unit = gold ? labels.gold : labels.coins;
    payout.value = `${labels.fee}: ${fee} ${unit} · ${labels.net}: ${gross - fee} ${unit}`;
}
form.addEventListener("input", showPayout);
window.addEventListener("pageshow", showPayout);
showPayout();
