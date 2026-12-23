//! Staff removal of a player's public character profile comment.
use super::*;
use crate::staff_actions::{self, AuditChange};

/// The removed text is never audited; the digest only refuses a stale form.
pub(super) struct ProfileComment {
    pub character: Uuid,
    pub comment: String,
    pub seen: String,
}

fn digest(comment: &str) -> String {
    hex::encode(Sha256::digest(comment.as_bytes()))
}

impl<A: AccountStateReader, I: Accounts> Players<A, I> {
    /// Empty unless the viewer may moderate this player.
    pub(super) async fn profile_comments(
        &self,
        context: CheckContext,
        id: Uuid,
    ) -> Result<Vec<ProfileComment>, Error> {
        match self
            .auth
            .check(context, Permission::ManageSupportEnforcement)
            .await
        {
            Ok(()) => {}
            Err(crate::rbac::Error::Denied) => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        }
        let mut conn = self.pool.acquire().await?;
        if !edit::player_only(&mut conn, context.account, id).await? {
            return Ok(Vec::new());
        }
        let rows: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT character_id,comment FROM character_profiles
             WHERE account_id=$1 AND character_id IS NOT NULL AND comment<>''
             ORDER BY character_id LIMIT 256",
        )
        .bind(id)
        .fetch_all(&mut *conn)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(character, comment)| ProfileComment {
                character,
                seen: digest(&comment),
                comment,
            })
            .collect())
    }
}

/// Runs inside the staff action transaction. An already empty comment is a
/// successful no-op; a comment changed since the form was shown is a conflict.
pub(super) async fn clear(
    db: &mut PgConnection,
    actor: Uuid,
    account: Uuid,
    character: Uuid,
    seen: &str,
) -> Result<Option<AuditChange>, staff_actions::Error> {
    if !edit::player_only(db, actor, account)
        .await
        .map_err(|_| staff_actions::Error::Unavailable)?
    {
        return Err(staff_actions::Error::Forbidden);
    }
    let comment: String = sqlx::query_scalar(
        "SELECT comment FROM character_profiles
         WHERE account_id=$1 AND character_id=$2 FOR UPDATE",
    )
    .bind(account)
    .bind(character)
    .fetch_optional(&mut *db)
    .await?
    .ok_or(staff_actions::Error::Invalid)?;
    if comment.is_empty() {
        return Ok(None);
    }
    if digest(&comment) != seen {
        return Err(staff_actions::Error::Conflict);
    }
    sqlx::query(
        "UPDATE character_profiles SET comment='', updated_at=now()
         WHERE account_id=$1 AND character_id=$2",
    )
    .bind(account)
    .bind(character)
    .execute(db)
    .await?;
    Ok(Some(AuditChange::ProfileComment { account, character }))
}
