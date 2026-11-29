//! Eligibility for a voluntary refund of a settled coin purchase.
use sqlx::PgConnection;
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("refund coin amount must be positive")]
    InvalidAmount,
    #[error("purchase is unavailable for refund")]
    UnavailablePurchase,
    #[error("refund exceeds the unspent coins from this purchase ({available} available)")]
    ExceedsUnspent { available: i64 },
    #[error("could not verify purchase coin allocations")]
    Unavailable,
}

/// Validate under the wallet lock. The caller must authorize the actor and
/// retain the transaction through an exact-lot debit or reservation. A signed
/// provider reversal follows its own recovery rules.
pub async fn check_in(
    db: &mut PgConnection,
    payer: Uuid,
    purchase: Uuid,
    coins: i64,
) -> Result<(), Refusal> {
    if coins <= 0 {
        return Err(Refusal::InvalidAmount);
    }
    let intent: Uuid = sqlx::query_scalar(
        "SELECT payment_intent_id FROM coin_purchase_orders
         WHERE id=$1 AND payer_account_id=$2 AND state='paid' AND NOT review_required
         FOR UPDATE",
    )
    .bind(purchase)
    .bind(payer)
    .fetch_optional(&mut *db)
    .await
    .map_err(|_| Refusal::Unavailable)?
    .ok_or(Refusal::UnavailablePurchase)?;

    let available = oteryn_wallet::unspent_purchase_coins_in(db, payer, purchase, intent)
        .await
        .map_err(|_| Refusal::Unavailable)?;
    if coins > available {
        return Err(Refusal::ExceedsUnspent { available });
    }
    Ok(())
}
