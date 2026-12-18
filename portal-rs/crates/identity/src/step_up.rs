//! Second proof for changing the credentials that can recover a signed-in account.
//!
//! A password and a live session are not enough here: whoever controls the
//! mailbox can set a new password by e-mail. The proof is the current confirmed
//! recovery key, or an authenticator code or backup code when TOTP is
//! enrolled. E-mailed codes never count.
//!
//! The key check is Argon2 work, so [`prepare`] runs it before the caller opens
//! its transaction, and [`verify`] only compares the matched digest with the
//! key stored under the account lock.
use crate::{
    AccountId,
    mfa::Mfa,
    recovery_key::{Argon2Slot, Error},
};
use sqlx::{PgConnection, PgExecutor};

/// Which action asks for the proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// Replacing, confirming a replacement of, or revoking a confirmed recovery
    /// key. Creating the first key needs no second proof.
    RecoveryKey,
    /// Adding or removing a passkey.
    Passkey,
    /// Confirming a new authenticator app, which then counts as a step-up.
    Totp,
}

/// The confirmed key digest that the proof matched before the transaction.
#[derive(Debug, Default)]
pub(crate) struct Prepared {
    key: Option<String>,
}

/// Whether `proof` could be a recovery key, so [`prepare`] needs Argon2 work.
/// Callers skip waiting for an Argon2 slot when it cannot.
pub(crate) fn may_be_key(proof: &str) -> bool {
    let proof = proof.trim();
    !(proof.is_empty()
        || proof.len() > 160
        || crate::mfa::valid_token(proof)
        || (proof.len() == 6 && proof.bytes().all(|b| b.is_ascii_digit())))
}

/// Matches `proof` against the confirmed key outside any transaction. Codes
/// shaped as authenticator or backup codes skip the Argon2 work.
pub(crate) async fn prepare<'e>(
    db: impl PgExecutor<'e>,
    argon2: &Argon2Slot,
    id: AccountId,
    proof: &str,
) -> Result<Prepared, Error> {
    if !may_be_key(proof) {
        return Ok(Prepared::default());
    }
    let proof = proof.trim();
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT key_hash FROM account_recovery_keys WHERE account_id=$1
           AND confirmed_at IS NOT NULL AND used_at IS NULL AND revoked_at IS NULL",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    let Some(stored) = stored else {
        return Ok(Prepared::default());
    };
    let normalized = crate::recovery_key::normalize(proof);
    let digest = stored.clone();
    let matched = argon2
        .run(move || crate::password::verify(&normalized, &digest))
        .await?;
    Ok(Prepared {
        key: matched.then_some(stored),
    })
}

/// Call under the account row lock in the mutation transaction. A TOTP step or
/// backup code is consumed with that transaction, so a rollback keeps it.
/// Returns whether the action may proceed.
pub(crate) async fn verify(
    conn: &mut PgConnection,
    mfa: Option<&Mfa>,
    id: AccountId,
    action: Action,
    prepared: &Prepared,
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
        Action::RecoveryKey | Action::Totp => key.is_some(),
        Action::Passkey => totp || key.is_some(),
    };
    if !required {
        return Ok(true);
    }
    // The key matched before the transaction is still the stored one.
    if key.is_some() && prepared.key == key {
        return Ok(true);
    }
    let proof = proof.trim();
    if !totp || proof.is_empty() || proof.len() > 160 {
        return Ok(false);
    }
    if let Some(mfa) = mfa
        && mfa.verify_totp_in_connection(conn, id, proof).await?
    {
        return Ok(true);
    }
    backup_code(conn, id, proof).await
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
