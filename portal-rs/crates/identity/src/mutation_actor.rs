//! Browser mutation identity. A cached account ID alone is not browser authorization.
use crate::AccountId;
use sqlx::{PgConnection, types::time::OffsetDateTime};

pub struct MutationActor {
    pub(crate) account: AccountId,
    binding: Option<String>,
}
impl MutationActor {
    /// Use the server-side session binding, never a submitted form value.
    pub fn browser(account: AccountId, binding: String) -> Self {
        Self {
            account,
            binding: Some(binding),
        }
    }
    /// Caller must hold the account row lock through mutation and commit.
    pub async fn live(&self, conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
        let Some(binding) = &self.binding else {
            return Ok(true);
        };
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM web_sessions WHERE account_id=$1 AND csrf_token=$2 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp())")
            .bind(self.account).bind(binding).fetch_one(conn).await
    }

    /// Resolve the existing server-side binding and validate it at the commit boundary.
    pub(crate) async fn live_before_commit(
        &self,
        conn: &mut PgConnection,
    ) -> Result<bool, sqlx::Error> {
        let Some(binding) = &self.binding else {
            return Ok(true);
        };
        let Some(hash) = self.session_hash(conn, binding).await? else {
            return Ok(false);
        };
        oteryn_db::live_browser_session(conn, self.account, &hash).await
    }

    async fn session_hash(
        &self,
        conn: &mut PgConnection,
        binding: &str,
    ) -> Result<Option<Vec<u8>>, sqlx::Error> {
        sqlx::query_scalar("SELECT id_hash FROM web_sessions WHERE account_id=$1 AND csrf_token=$2")
            .bind(self.account)
            .bind(binding)
            .fetch_optional(conn)
            .await
    }

    pub(crate) async fn before_rotation(
        &self,
        conn: &mut PgConnection,
    ) -> Result<Option<SessionDeadline>, sqlx::Error> {
        let Some(binding) = &self.binding else {
            return Ok(Some(SessionDeadline(None)));
        };
        let Some(hash) = self.session_hash(conn, binding).await? else {
            return Ok(None);
        };
        SessionDeadline::lock(conn, self.account, &hash).await
    }

    /// Resolve the current browser identity and credential generation under the account lock.
    pub(crate) async fn ceremony_identity(
        &self,
        conn: &mut PgConnection,
    ) -> Result<Option<(Vec<u8>, i64)>, sqlx::Error> {
        let Some(binding) = &self.binding else {
            return Ok(None);
        };
        sqlx::query_as("SELECT s.id_hash,a.native_security_generation FROM web_sessions s JOIN accounts a ON a.id=s.account_id WHERE s.account_id=$1 AND s.csrf_token=$2 AND s.idle_expires_at>clock_timestamp() AND s.absolute_expires_at>clock_timestamp() FOR UPDATE OF s")
            .bind(self.account).bind(binding).fetch_optional(conn).await
    }
}
/// Caller holds the account lock, preventing new sessions during revocation.
pub(crate) async fn lock_browser_sessions(
    conn: &mut PgConnection,
    account: AccountId,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT id_hash FROM web_sessions WHERE account_id=$1 ORDER BY id_hash FOR UPDATE")
        .bind(account)
        .execute(conn)
        .await?;
    Ok(())
}

/// A validated session's expiry, retained across this transaction's own revocation.
#[derive(Debug)]
pub struct SessionDeadline(Option<OffsetDateTime>);

impl SessionDeadline {
    /// The caller holds the account lock. This locks the original session.
    pub async fn lock(
        conn: &mut PgConnection,
        account: AccountId,
        hash: &[u8],
    ) -> Result<Option<Self>, sqlx::Error> {
        if !oteryn_db::live_browser_session(conn, account, hash).await? {
            return Ok(None);
        }
        let deadline = sqlx::query_scalar(
            "SELECT LEAST(idle_expires_at,absolute_expires_at) FROM web_sessions WHERE id_hash=$1",
        )
        .bind(hash)
        .fetch_one(conn)
        .await?;
        Ok(Some(Self(Some(deadline))))
    }

    /// The held locks prevent external revocation or generation changes.
    /// Check the database clock again after writes that invalidate the session.
    pub async fn still_live(&self, conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
        let Some(deadline) = self.0 else {
            return Ok(true);
        };
        sqlx::query_scalar("SELECT $1::timestamptz > clock_timestamp()")
            .bind(deadline)
            .fetch_one(conn)
            .await
    }
}

/// Account-only service calls are trusted internal operations, not browser entry points.
impl From<AccountId> for MutationActor {
    fn from(account: AccountId) -> Self {
        Self {
            account,
            binding: None,
        }
    }
}
impl std::fmt::Debug for MutationActor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MutationActor")
            .field("account", &self.account)
            .finish_non_exhaustive()
    }
}
