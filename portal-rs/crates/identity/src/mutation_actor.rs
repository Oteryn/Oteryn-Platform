//! Browser mutation identity. A cached account ID alone is not browser authorization.
use crate::AccountId;
use sqlx::PgConnection;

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
        let hash: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT id_hash FROM web_sessions WHERE account_id=$1 AND csrf_token=$2",
        )
        .bind(self.account)
        .bind(binding)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(hash) = hash else {
            return Ok(false);
        };
        oteryn_db::live_browser_session(conn, self.account, &hash).await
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
