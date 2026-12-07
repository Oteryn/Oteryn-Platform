//! Owner-authored notes on a completed UTC week.
use super::{EditScope, Error, Reports, Result, Week, validate_note_body};
use serde::Serialize;
use uuid::Uuid;

#[derive(Debug, Serialize, sqlx::FromRow)]
pub(super) struct WeeklyNote {
    id: Uuid,
    week_start: i64,
    pub body: String,
}

impl Reports {
    pub(super) async fn weekly_note(
        &self,
        account: Uuid,
        week: Week,
    ) -> Result<(i64, Option<String>)> {
        sqlx::query_as(
            "SELECT a.pd_weekly_note_revision,n.body FROM accounts a
             LEFT JOIN pd_weekly_notes n ON n.account_id=a.id AND n.week_start=$2
             WHERE a.id=$1",
        )
        .bind(account)
        .bind(week.start)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::Denied)
    }

    #[cfg(test)]
    pub(super) async fn save_weekly_note(
        &self,
        account: Uuid,
        week: Week,
        revision: i64,
        body: &str,
    ) -> Result<()> {
        self.save_weekly_note_with_session(account, week, revision, body, None)
            .await
    }

    pub(super) async fn save_weekly_note_with_session(
        &self,
        account: Uuid,
        week: Week,
        revision: i64,
        body: &str,
        session_hash: Option<&[u8]>,
    ) -> Result<()> {
        validate_note_body(body)?;
        let mut tx = self.pool.begin().await?;
        EditScope::WeeklyNote
            .advance(&mut tx, account, revision)
            .await?;

        if body.trim().is_empty() {
            sqlx::query("DELETE FROM pd_weekly_notes WHERE account_id=$1 AND week_start=$2")
                .bind(account)
                .bind(week.start)
                .execute(&mut *tx)
                .await?;
        } else {
            sqlx::query(
                "INSERT INTO pd_weekly_notes(id,account_id,week_start,body) VALUES($1,$2,$3,$4)
                 ON CONFLICT(account_id,week_start) DO UPDATE SET body=excluded.body",
            )
            .bind(Uuid::now_v7())
            .bind(account)
            .bind(week.start)
            .bind(body)
            .execute(&mut *tx)
            .await?;
        }
        if let Some(hash) = session_hash
            && !oteryn_db::live_browser_session(&mut tx, account, hash).await?
        {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn export_weekly_notes(
        &self,
        account: Uuid,
        id: Option<Uuid>,
    ) -> Result<Vec<WeeklyNote>> {
        if let Some(id) = id {
            if id.get_version_num() != 7 {
                return Err(Error::Invalid);
            }
            let note = sqlx::query_as(
                "SELECT id,week_start,body FROM pd_weekly_notes WHERE account_id=$1 AND id=$2",
            )
            .bind(account)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(Error::Denied)?;
            return Ok(vec![note]);
        }
        let notes = sqlx::query_as(
            "SELECT id,week_start,body FROM pd_weekly_notes WHERE account_id=$1
             ORDER BY week_start DESC LIMIT 10001",
        )
        .bind(account)
        .fetch_all(&self.pool)
        .await?;
        if notes.len() > 10000 {
            return Err(Error::Unavailable);
        }
        Ok(notes)
    }
}
