use super::coin_ports::wallet_error;
use crate::Error;
use sqlx::PgConnection;
use uuid::Uuid;

pub(super) async fn quote_amount(
    db: &mut PgConnection,
    seller: Uuid,
    amount: i64,
    free_first: bool,
) -> Result<i64, Error> {
    if free_first
        && !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM bazaar_listings WHERE owner=$1 AND kind='character')",
        )
        .bind(seller)
        .fetch_one(&mut *db)
        .await?
    {
        return Ok(0);
    }

    Ok(amount)
}

const BROWSER_QUOTES: &str = "bazaar_listing_deposit_quotes";

/// Store a bounded set of simultaneous form quotes in the authenticated
/// session. An atomic row update preserves quotes issued on other replicas.
pub(super) async fn issue_browser_quote(
    db: &mut PgConnection,
    seller: Uuid,
    session_hash: &[u8; 32],
    request: Uuid,
    amount: i64,
) -> Result<bool, sqlx::Error> {
    let updated = sqlx::query(
        "UPDATE web_sessions SET data=jsonb_set(data,ARRAY[$5::text],
            CASE WHEN jsonb_array_length(data->$5::text)>=16 THEN (data->$5::text)-0
                 ELSE COALESCE(data->$5::text,'[]'::jsonb) END
            || jsonb_build_array(jsonb_build_object('request',$3::uuid,'amount',$4::bigint)))
         WHERE id_hash=$1 AND account_id=$2
           AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
    )
    .bind(session_hash.as_slice())
    .bind(seller)
    .bind(request)
    .bind(amount)
    .bind(BROWSER_QUOTES)
    .execute(db)
    .await?;
    Ok(updated.rows_affected() == 1)
}

pub(super) async fn browser_quote_matches(
    db: &mut PgConnection,
    seller: Uuid,
    session_hash: &[u8; 32],
    request: Uuid,
    amount: i64,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM web_sessions WHERE id_hash=$1 AND account_id=$2
           AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()
           AND data->$5::text @> jsonb_build_array(jsonb_build_object('request',$3::uuid,'amount',$4::bigint)))",
    )
    .bind(session_hash.as_slice())
    .bind(seller)
    .bind(request)
    .bind(amount)
    .bind(BROWSER_QUOTES)
    .fetch_one(db)
    .await
}

/// The runtime holds the issuer and Wallet locks and checked the quote.
pub(crate) async fn charge(
    db: &mut PgConnection,
    listing: Uuid,
    seller: Uuid,
    amount: i64,
) -> Result<(), Error> {
    record_operation(
        db,
        listing,
        listing,
        seller,
        -amount,
        "bazaar-listing-deposit",
    )
    .await?;
    oteryn_wallet::debit_in(db, listing, seller, amount)
        .await
        .map_err(wallet_error)?;
    // Preserve room for a future refund even if the seller tops up before sale.
    oteryn_wallet::reserve_incoming_in(db, listing, seller, amount)
        .await
        .map_err(wallet_error)?;
    Ok(())
}

pub(crate) async fn finish(db: &mut PgConnection, listing: Uuid, sold: bool) -> Result<(), Error> {
    if sold {
        refund(db, listing).await?;
        return Ok(());
    }
    // Unsold terminal transitions consume the capacity without a wallet credit.
    let Some((seller, amount)) = sqlx::query_as::<_, (Uuid, i64)>(
        "SELECT owner,listing_deposit_tc FROM bazaar_listings WHERE id=$1 AND listing_deposit_tc>0",
    )
    .bind(listing)
    .fetch_optional(&mut *db)
    .await?
    else {
        return Ok(());
    };
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(seller)
        .fetch_one(&mut *db)
        .await?;
    let consumed = sqlx::query(
        "DELETE FROM wallet_incoming_capacity WHERE id=$1 AND account_id=$2 AND amount=$3",
    )
    .bind(listing)
    .bind(seller)
    .bind(amount)
    .execute(&mut *db)
    .await?;
    if consumed.rows_affected() != 1
        && !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM bazaar_deposit_refunds WHERE listing_id=$1)",
        )
        .bind(listing)
        .fetch_one(&mut *db)
        .await?
    {
        return Err(Error::IllegalTransition);
    }

    Ok(())
}

pub(crate) async fn refund(db: &mut PgConnection, listing: Uuid) -> Result<Option<Uuid>, Error> {
    let amount: i64 =
        sqlx::query_scalar("SELECT listing_deposit_tc FROM bazaar_listings WHERE id=$1")
            .bind(listing)
            .fetch_one(&mut *db)
            .await?;
    if amount == 0 {
        return Ok(None);
    }
    // Existing refunds keep their original operation. New refunds claim a
    // UUIDv7 under the listing lock, together with the capacity and lot effects.
    sqlx::query("SELECT id FROM bazaar_listings WHERE id=$1 FOR UPDATE")
        .bind(listing)
        .fetch_one(&mut *db)
        .await?;
    sqlx::query(
        "INSERT INTO bazaar_deposit_refunds(listing_id,operation_id)
         VALUES ($1,COALESCE((SELECT id FROM wallet_operations WHERE reference_id=$1
            AND reason='bazaar-listing-deposit-refund' ORDER BY id LIMIT 1),$2))
         ON CONFLICT(listing_id) DO NOTHING",
    )
    .bind(listing)
    .bind(oteryn_core::new_id())
    .execute(&mut *db)
    .await?;
    let operation =
        sqlx::query_scalar("SELECT operation_id FROM bazaar_deposit_refunds WHERE listing_id=$1")
            .bind(listing)
            .fetch_one(&mut *db)
            .await?;
    oteryn_wallet::bazaar_funding::refund_deposit_in(db, operation, listing, amount)
        .await
        .map_err(wallet_error)?;
    Ok(Some(operation))
}

async fn record_operation(
    db: &mut PgConnection,
    operation: Uuid,
    listing: Uuid,
    seller: Uuid,
    amount: i64,
    reason: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id,reason)
         VALUES($1,'adjustment',$2,$3,$4,$5)",
    )
    .bind(operation)
    .bind(seller)
    .bind(amount)
    .bind(listing)
    .bind(reason)
    .execute(db)
    .await?;
    Ok(())
}
