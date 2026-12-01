//! Stable Platform sanction identities shared by report linking and player appeals.
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub(crate) enum Source {
    Legacy,
    Typed,
    Registered,
}

impl Source {
    /// Call after locking the owner account, in the same order as staff enforcement.
    pub(crate) async fn lock(
        self,
        db: &mut PgConnection,
        id: Uuid,
        owner: Uuid,
        exclusive: bool,
    ) -> Result<(), sqlx::Error> {
        let lookup = match self {
            Self::Legacy => "SELECT id FROM sanctions WHERE id=$1 AND account_id=$2",
            Self::Typed => {
                "SELECT id FROM support_enforcement_decisions WHERE id=$1 AND account_id=$2"
            }
            Self::Registered => {
                "SELECT sanction_id FROM support_appeal_workflows WHERE sanction_id=$1 AND owner_id=$2"
            }
        };
        let lock = if exclusive { "FOR UPDATE" } else { "FOR SHARE" };
        sqlx::query(AssertSqlSafe(format!("{lookup} {lock}")))
            .bind(id)
            .bind(owner)
            .fetch_one(db)
            .await?;
        Ok(())
    }
}
