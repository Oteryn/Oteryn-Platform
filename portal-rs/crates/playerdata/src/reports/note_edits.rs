use super::{Error, Result};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

pub(super) struct Draft {
    pub body: String,
    pub revision: String,
}

impl Draft {
    pub async fn open(
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        scope: &str,
        row: Option<(String, Uuid)>,
    ) -> Result<Self> {
        let (body, revision, present) = if let Some((body, revision)) = row {
            (body, revision, 1)
        } else {
            let revision: Option<Uuid> = sqlx::query_scalar(
                "SELECT revision FROM pd_note_clear_revisions WHERE account_id=$1",
            )
            .bind(account)
            .fetch_optional(&mut **tx)
            .await?;
            (String::new(), revision.unwrap_or_default(), 0)
        };
        let mut token = Sha256::new();
        token.update(account.as_bytes());
        token.update([present]);
        token.update(revision.as_bytes());
        token.update(scope.as_bytes());
        Ok(Self {
            body,
            revision: format!("{:x}", token.finalize()),
        })
    }

    pub fn expect(&self, received: &str) -> Result<()> {
        if received.len() != 64
            || !received
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(Error::Invalid);
        }
        if self.revision != received {
            return Err(Error::Conflict);
        }
        Ok(())
    }
}

pub(super) async fn record_clear(tx: &mut Transaction<'_, Postgres>, account: Uuid) -> Result<()> {
    sqlx::query(
        "INSERT INTO pd_note_clear_revisions(account_id,revision) VALUES($1,gen_random_uuid())
         ON CONFLICT(account_id) DO UPDATE SET revision=excluded.revision",
    )
    .bind(account)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
