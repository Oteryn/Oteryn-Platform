//! Compare and advance the browser form revision in the same transaction as its write.
use sqlx::PgConnection;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub(crate) enum FormRevision {
    WeeklyNote,
    SessionNote,
    CharacterNote,
    ReportEmail,
    Atlas,
}

impl FormRevision {
    fn surface(self) -> &'static str {
        match self {
            Self::WeeklyNote => "weekly-note",
            Self::SessionNote => "session-note",
            Self::CharacterNote => "character-note",
            Self::ReportEmail => "report-email",
            Self::Atlas => "atlas",
        }
    }

    pub(crate) async fn current<'e>(
        self,
        db: impl sqlx::PgExecutor<'e>,
        account: Uuid,
    ) -> Result<Uuid, sqlx::Error> {
        Ok(sqlx::query_scalar(
            "SELECT revision FROM pd_journal_form_revisions WHERE account_id=$1 AND surface=$2",
        )
        .bind(account)
        .bind(self.surface())
        .fetch_optional(db)
        .await?
        .unwrap_or(Uuid::nil()))
    }

    pub(crate) async fn advance(
        self,
        tx: &mut PgConnection,
        account: Uuid,
        expected: Option<Uuid>,
    ) -> Result<bool, sqlx::Error> {
        let changed = sqlx::query(
            "INSERT INTO pd_journal_form_revisions(account_id,surface,revision)
             SELECT $1,$2,$3
             WHERE $4::uuid IS NULL OR $4=$5 OR EXISTS (
                 SELECT 1 FROM pd_journal_form_revisions WHERE account_id=$1 AND surface=$2)
             ON CONFLICT(account_id,surface) DO UPDATE SET revision=excluded.revision
             WHERE $4 IS NULL OR pd_journal_form_revisions.revision=$4",
        )
        .bind(account)
        .bind(self.surface())
        .bind(Uuid::now_v7())
        .bind(expected)
        .bind(Uuid::nil())
        .execute(tx)
        .await?;
        Ok(changed.rows_affected() == 1)
    }
}
