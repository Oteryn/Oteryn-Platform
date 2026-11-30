//! Read-only projections for the authenticated Wallet owner.
use crate::{Balance, Error, Refusal, store_sinks::StoreBalance};
use sqlx::PgExecutor;
use time::{OffsetDateTime, UtcOffset};
use uuid::Uuid;

/// Read committed balances and pending lots in a single PostgreSQL snapshot.
/// The caller is responsible for authorizing access to this Wallet.
pub async fn read_balance<'db>(
    db: impl PgExecutor<'db>,
    account: Uuid,
) -> Result<StoreBalance, Error> {
    let rows: Vec<(i64, i64, Option<OffsetDateTime>, Option<i64>)> = sqlx::query_as(
        "WITH balance AS (
             SELECT COALESCE(sum(available_delta),0)::bigint AS available,
                    COALESCE(sum(reserved_delta),0)::bigint AS reserved
             FROM wallet_entries WHERE account_id=$1
         ), pending AS (
             SELECT matures_at, sum(remaining)::bigint AS amount
             FROM wallet_purchase_lots
             WHERE account_id=$1 AND matures_at>statement_timestamp() AND remaining>0
             GROUP BY matures_at
         )
         SELECT available,reserved,matures_at,amount
         FROM balance LEFT JOIN pending ON true ORDER BY matures_at",
    )
    .bind(account)
    .fetch_all(db)
    .await?;
    let &(available, reserved, _, _) = rows.first().ok_or(Refusal::TransferStateUnknown)?;
    let balance = Balance::existing(available, reserved)?;
    let pending_by_maturity: Vec<_> = rows
        .into_iter()
        .filter_map(|(_, _, date, amount)| date.zip(amount))
        .collect();
    let pending = pending_by_maturity
        .iter()
        .try_fold(0_i64, |sum, (_, amount)| {
            sum.checked_add(*amount).ok_or(Refusal::Overflow)
        })?;
    if pending > balance.available {
        return Err(Refusal::TransferStateUnknown.into());
    }
    Ok(StoreBalance {
        transferable: balance.available - pending,
        pending,
        reserved: balance.reserved,
        pending_by_maturity,
    })
}

impl StoreBalance {
    /// Explain a refused outgoing action using this snapshot and the deadline
    /// reported by the outgoing guard. This projection grants no permission.
    pub fn transfer_timing(
        &self,
        amount: i64,
        recovery: Option<OffsetDateTime>,
    ) -> Option<Refusal> {
        if amount > self.transferable + self.pending {
            return Some(Refusal::InsufficientFunds);
        }
        let mut shortfall = amount - self.transferable;
        if shortfall > 0 {
            for &(date, pending) in &self.pending_by_maturity {
                shortfall -= pending;
                if shortfall <= 0 {
                    return Some(Refusal::CoinsPendingMaturity {
                        transferable: self.transferable,
                        eligible_at: recovery.map_or(date, |until| date.max(until)),
                    });
                }
            }
        }
        recovery.map(|until| Refusal::SensitiveHold { until })
    }
}

/// Render the UTC instant with the player's date convention.
pub fn utc_date(lang: &str, date: OffsetDateTime) -> String {
    let date = date.to_offset(UtcOffset::UTC);
    let (year, month, day) = date.to_calendar_date();
    let (hour, minute, second) = date.to_hms();
    let time = format!("{hour:02}:{minute:02}:{second:02} UTC");
    if lang == "pl" {
        format!("{day:02}.{:02}.{year}, {time}", u8::from(month))
    } else {
        let months = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        format!(
            "{} {day}, {year}, {time}",
            months[usize::from(u8::from(month) - 1)]
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn transfer_timing_covers_the_shortfall_and_combines_both_deadlines() {
        let first = datetime!(2090-01-01 10:15 UTC);
        let second = datetime!(2090-01-02 12:30 UTC);
        let later = datetime!(2090-01-03 12:30 UTC);
        let snapshot = StoreBalance {
            transferable: 50,
            pending: 125,
            reserved: 20,
            pending_by_maturity: vec![(first, 65), (second, 60)],
        };
        for (amount, recovery, expected) in [
            (50, None, None),
            (
                50,
                Some(first),
                Some(Refusal::SensitiveHold { until: first }),
            ),
            (176, None, Some(Refusal::InsufficientFunds)),
            (176, Some(later), Some(Refusal::InsufficientFunds)),
            (
                115,
                None,
                Some(Refusal::CoinsPendingMaturity {
                    transferable: 50,
                    eligible_at: first,
                }),
            ),
            (
                116,
                None,
                Some(Refusal::CoinsPendingMaturity {
                    transferable: 50,
                    eligible_at: second,
                }),
            ),
            (
                116,
                Some(first),
                Some(Refusal::CoinsPendingMaturity {
                    transferable: 50,
                    eligible_at: second,
                }),
            ),
            (
                116,
                Some(later),
                Some(Refusal::CoinsPendingMaturity {
                    transferable: 50,
                    eligible_at: later,
                }),
            ),
        ] {
            assert_eq!(snapshot.transfer_timing(amount, recovery), expected);
        }
    }
}
