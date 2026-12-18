//! Second proof for changing the credentials that can recover a signed-in account.
//!
//! A password and a live session are not enough here: whoever controls the
//! mailbox can set a new password by e-mail. The proof is therefore an
//! authenticator code or backup code when TOTP is enrolled, otherwise the
//! current confirmed recovery key. E-mailed codes never count.
use crate::{AccountId, mfa::Mfa};
use sqlx::PgConnection;

/// Which action asks for the proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// Replacing, confirming a replacement of, or revoking a confirmed recovery
    /// key. Creating the first key needs no second proof.
    RecoveryKey,
    /// Adding or removing a passkey.
    Passkey,
}

/// Call under the account row lock in the mutation transaction. A TOTP step or
/// backup code is consumed with that transaction, so a rollback keeps it.
/// Returns whether the action may proceed.
pub(crate) async fn verify(
    conn: &mut PgConnection,
    mfa: Option<&Mfa>,
    id: AccountId,
    action: Action,
    proof: &str,
) -> Result<bool, sqlx::Error> {
    let (totp, key): (bool, Option<String>) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM account_mfa_totp WHERE account_id=$1 AND confirmed),
                (SELECT key_hash FROM account_recovery_keys WHERE account_id=$1
                 AND confirmed_at IS NOT NULL AND used_at IS NULL AND revoked_at IS NULL)",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    let required = match action {
        Action::RecoveryKey => key.is_some(),
        Action::Passkey => totp || key.is_some(),
    };
    if !required {
        return Ok(true);
    }
    let proof = proof.trim();
    if proof.is_empty() || proof.len() > 160 {
        return Ok(false);
    }
    if totp {
        if let Some(mfa) = mfa
            && mfa.verify_totp_in_connection(conn, id, proof).await?
        {
            return Ok(true);
        }
        return backup_code(conn, id, proof).await;
    }
    let Some(stored) = key else {
        return Ok(false);
    };
    let unavailable = |_| sqlx::Error::Protocol("recovery key verification unavailable".into());
    crate::recovery_key::Argon2Slot::acquire()
        .await
        .map_err(unavailable)?
        .matches_digest(Some(stored), proof)
        .await
        .map_err(unavailable)
}

async fn backup_code(
    conn: &mut PgConnection,
    id: AccountId,
    proof: &str,
) -> Result<bool, sqlx::Error> {
    if !crate::mfa::valid_token(proof) {
        return Ok(false);
    }
    let used =
        sqlx::query("DELETE FROM account_recovery_codes WHERE account_id=$1 AND code_hash=$2")
            .bind(id)
            .bind(crate::mfa::digest(&proof.to_ascii_lowercase()))
            .execute(conn)
            .await?
            .rows_affected();
    Ok(used == 1)
}
