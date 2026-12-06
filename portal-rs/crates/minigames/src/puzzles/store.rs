use super::*;
use oteryn_identity::accounts::Accounts;
use oteryn_world::{VersionStatus, WorldStore};
use sqlx::{PgPool, Postgres, Row, Transaction};

#[derive(Debug, Clone)]
pub struct Puzzles {
    pool: PgPool,
    world: WorldStore,
    flags: Flags,
}
impl Puzzles {
    pub fn new(pool: PgPool, world: WorldStore, flags: Flags) -> Self {
        Self { pool, world, flags }
    }
    fn enabled(&self) -> Result<(), Error> {
        if self.flags.daily_puzzles {
            Ok(())
        } else {
            Err(Error::Disabled)
        }
    }
    async fn eligible(&self, account: Uuid) -> Result<(), Error> {
        self.enabled()?;
        let account = Accounts {
            pool: self.pool.clone(),
        }
        .find_by_id(account)
        .await?;
        if account.is_some_and(|account| {
            account.status == "active" && account.email_verified_at.is_some()
        }) {
            Ok(())
        } else {
            Err(Error::Forbidden)
        }
    }
    async fn visible(&self, definition: &Definition) -> Result<(), Error> {
        if self.sources_visible(definition).await? {
            Ok(())
        } else {
            Err(Error::Unavailable)
        }
    }

    async fn sources_visible(&self, definition: &Definition) -> Result<bool, Error> {
        definition.validate()?;
        // The published definition is pinned, but every source must still be
        // approved and present together in the current world projection.
        let mut active_version = None;
        for choice in &definition.choices {
            let Some(entity) = self
                .world
                .get_entity(&choice.source.kind, &choice.source.key)
                .await
                .map_err(|_| Error::Unavailable)?
            else {
                return Ok(false);
            };
            if active_version.is_some_and(|version| version != entity.version_id) {
                return Ok(false);
            }
            active_version = Some(entity.version_id);
        }
        Ok(true)
    }
    async fn visible_locked(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        definition: &Definition,
        publication_version: Option<Uuid>,
    ) -> Result<(), Error> {
        for choice in &definition.choices {
            oteryn_db::mutation_budget(tx).await?;
            let entity = self
                .world
                .get_entity_locked(tx, &choice.source.kind, &choice.source.key)
                .await
                .map_err(|_| Error::Unavailable)?
                .ok_or(Error::Unavailable)?;
            if publication_version.is_some_and(|version| version != entity.version_id) {
                return Err(Error::Unavailable);
            }
        }
        Ok(())
    }
    /// Caller is a trusted editorial service with publication authority. Definitions
    /// cannot be replaced, including after a wrong answer or before their day.
    pub async fn publish(
        &self,
        day: Date,
        definition: Definition,
        media: Option<Media>,
    ) -> Result<Uuid, Error> {
        self.enabled()?;
        definition.validate_publication()?;
        let mut tx = crate::browser::begin(&self.pool).await?;
        let id = self
            .insert_publication(&mut tx, day, &definition, media)
            .await?;
        tx.commit().await?;
        Ok(id)
    }

    pub(super) async fn source_commit(&self, version: Uuid) -> Result<String, Error> {
        let report = self
            .world
            .import_report(version)
            .await
            .map_err(|_| Error::Unavailable)?
            .filter(|report| report.status == VersionStatus::Ready)
            .ok_or(Error::Unavailable)?;
        Ok(report.source_commit)
    }

    pub(super) async fn insert_publication(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        day: Date,
        definition: &Definition,
        media: Option<Media>,
    ) -> Result<Uuid, Error> {
        definition.validate_publication()?;
        self.visible_locked(tx, definition, Some(definition.world_version))
            .await?;
        // Keep the world pointer locked before taking the per-day publication lock.
        sqlx::query(
            "SELECT pg_advisory_xact_lock('puzzles_daily'::regclass::oid::int, $1::date - DATE '2000-01-01')",
        )
        .bind(day)
        .execute(&mut **tx)
        .await?;
        match (&media, definition.kind) {
            (None, Kind::Quiz) => {}
            (Some(media), Kind::Monster | Kind::Atlas) if media.kind == definition.kind => {
                // Entity visibility fences the publication UUID independently of
                // the source commit that names both media pipelines' artifacts.
                let expected: Option<String> = sqlx::query_scalar(
                    "SELECT source_commit FROM world_versions WHERE id=$1 AND status='ready' FOR SHARE",
                )
                .bind(definition.world_version)
                .fetch_optional(&mut **tx)
                .await?;
                if expected.as_deref() != Some(media.source_commit.as_str())
                    || media.bytes.is_empty()
                    || media.bytes.len() > 1_048_576
                {
                    return Err(Error::Unavailable);
                }
            }
            _ => return Err(Error::Invalid),
        }
        let id = Uuid::now_v7();
        let result = sqlx::query("INSERT INTO puzzles_daily (id,day,kind,world_version,definition,image) SELECT $1,$2,$3,$4,$5,$6 WHERE $2 >= (clock_timestamp() AT TIME ZONE 'UTC')::date AND NOT EXISTS (SELECT 1 FROM puzzles_daily WHERE day=$2 AND world_version<>$4) ON CONFLICT (day,kind) DO NOTHING")
            .bind(id).bind(day).bind(definition.kind.key()).bind(definition.world_version)
            .bind(sqlx::types::Json(definition)).bind(media.map(|media| media.bytes))
            .execute(&mut **tx).await?;
        if result.rows_affected() == 0 {
            return Err(Error::Conflict);
        }
        Ok(id)
    }
    pub async fn today(&self, account: Uuid) -> Result<Vec<Daily>, Error> {
        self.eligible(account).await?;
        let rows = sqlx::query("SELECT p.id,p.day,p.definition,p.image IS NOT NULL AS has_image,a.choice,a.correct FROM puzzles_daily p LEFT JOIN puzzles_answers a ON a.puzzle_id=p.id AND a.account_id=$1 WHERE p.day=(clock_timestamp() AT TIME ZONE 'UTC')::date ORDER BY p.kind")
            .bind(account).fetch_all(&self.pool).await?;
        let has_scheduled_puzzles = !rows.is_empty();
        let mut daily = Vec::new();
        for row in rows {
            let definition: sqlx::types::Json<Definition> = row.try_get("definition")?;
            if !self.sources_visible(&definition).await? {
                continue;
            }
            let choice: Option<i16> = row.try_get("choice")?;
            daily.push(Daily {
                id: row.try_get("id")?,
                day: row.try_get("day")?,
                kind: definition.kind,
                question: definition.question.clone(),
                clue: definition.clue.clone(),
                choices: definition
                    .choices
                    .iter()
                    .map(|choice| choice.label.clone())
                    .collect(),
                has_image: row.try_get("has_image")?,
                answer: choice
                    .map(|choice| -> Result<_, Error> {
                        Ok(Answer {
                            choice: u8::try_from(choice).map_err(|_| Error::Invalid)?,
                            correct: row.try_get("correct")?,
                            replayed: true,
                        })
                    })
                    .transpose()?,
            });
        }
        if has_scheduled_puzzles && daily.is_empty() {
            return Err(Error::Unavailable);
        }
        Ok(daily)
    }
    pub async fn image(&self, account: Uuid, id: Uuid) -> Result<Vec<u8>, Error> {
        self.eligible(account).await?;
        let row = sqlx::query("SELECT definition,image FROM puzzles_daily WHERE id=$1 AND day=(clock_timestamp() AT TIME ZONE 'UTC')::date")
            .bind(id).fetch_optional(&self.pool).await?.ok_or(Error::NotFound)?;
        let definition: sqlx::types::Json<Definition> = row.try_get("definition")?;
        self.visible(&definition).await?;
        row.try_get::<Option<Vec<u8>>, _>("image")?
            .ok_or(Error::NotFound)
    }
    pub async fn answer(&self, account: Uuid, id: Uuid, choice: u8) -> Result<Answer, Error> {
        self.answer_with_session(account, id, choice, None).await
    }

    pub(super) async fn answer_with_session(
        &self,
        account: Uuid,
        id: Uuid,
        choice: u8,
        session: Option<&oteryn_web::session::BrowserSession>,
    ) -> Result<Answer, Error> {
        self.eligible(account).await?;
        let definition: sqlx::types::Json<Definition> = sqlx::query_scalar(
            "SELECT definition FROM puzzles_daily WHERE id=$1 AND day=(clock_timestamp() AT TIME ZONE 'UTC')::date",
        ).bind(id).fetch_optional(&self.pool).await?.ok_or(Error::NotFound)?;
        self.visible(&definition).await?;
        if usize::from(choice) >= definition.choices.len() {
            return Err(Error::Invalid);
        }
        // Public source APIs acquire their own pool connections. Finish those
        // reads before the transaction, then recheck account eligibility under lock.
        self.eligible(account).await?;
        let mut tx = crate::browser::begin(&self.pool).await?;
        // Account before domain rows: suspension and answering serialize at commit.
        let state: Option<(String, bool)> = sqlx::query_as(
            "SELECT status,email_verified_at IS NOT NULL FROM accounts WHERE id=$1 FOR UPDATE",
        )
        .bind(account)
        .fetch_optional(&mut *tx)
        .await?;
        if !state.is_some_and(|(status, verified)| status == "active" && verified) {
            return Err(Error::Forbidden);
        }

        self.visible_locked(&mut tx, &definition, None).await?;

        // Serialize all three kinds for an account, including first-use races.
        sqlx::query("INSERT INTO puzzles_streaks (account_id) VALUES ($1) ON CONFLICT DO NOTHING")
            .bind(account)
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT account_id FROM puzzles_streaks WHERE account_id=$1 FOR UPDATE")
            .bind(account)
            .fetch_one(&mut *tx)
            .await?;
        // Read wall-clock UTC after acquiring the lock: a queued request crossing
        // midnight cannot answer yesterday's puzzle using transaction start time.
        let today: Date = sqlx::query_scalar("SELECT (clock_timestamp() AT TIME ZONE 'UTC')::date")
            .fetch_one(&mut *tx)
            .await?;
        let available: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM puzzles_daily WHERE id=$1 AND day=$2)")
                .bind(id)
                .bind(today)
                .fetch_one(&mut *tx)
                .await?;
        if !available {
            return Err(Error::NotFound);
        }
        let existing: Option<(i16, bool)> = sqlx::query_as(
            "SELECT choice,correct FROM puzzles_answers WHERE account_id=$1 AND puzzle_id=$2",
        )
        .bind(account)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((previous, correct)) = existing {
            if previous != i16::from(choice) {
                return Err(Error::Conflict);
            }
            if let Some(session) = session
                && !session.live_in(&mut tx).await?
            {
                return Err(Error::Forbidden);
            }
            tx.commit().await?;
            return Ok(Answer {
                choice,
                correct,
                replayed: true,
            });
        }
        let correct = choice == definition.correct_choice;
        sqlx::query("INSERT INTO puzzles_answers (account_id,puzzle_id,choice,correct) VALUES ($1,$2,$3,$4)")
            .bind(account).bind(id).bind(i16::from(choice)).bind(correct).execute(&mut *tx).await?;
        let completed: i64 = sqlx::query_scalar("SELECT count(*) FROM puzzles_answers a JOIN puzzles_daily p ON p.id=a.puzzle_id WHERE a.account_id=$1 AND p.day=$2 AND a.correct")
            .bind(account).bind(today).fetch_one(&mut *tx).await?;
        if completed == 3 {
            sqlx::query("UPDATE puzzles_streaks SET current_streak=CASE WHEN last_completed=$2-1 THEN current_streak+1 ELSE 1 END, best_streak=GREATEST(best_streak,CASE WHEN last_completed=$2-1 THEN current_streak+1 ELSE 1 END), last_completed=$2,updated_at=now() WHERE account_id=$1 AND (last_completed IS NULL OR last_completed<$2)")
                .bind(account).bind(today).execute(&mut *tx).await?;
        }
        let still_today: bool =
            sqlx::query_scalar("SELECT (clock_timestamp() AT TIME ZONE 'UTC')::date=$1")
                .bind(today)
                .fetch_one(&mut *tx)
                .await?;
        if !still_today {
            return Err(Error::NotFound);
        }
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::Forbidden);
        }
        tx.commit().await?;
        Ok(Answer {
            choice,
            correct,
            replayed: false,
        })
    }
    pub async fn progress(&self, account: Uuid) -> Result<Progress, Error> {
        self.eligible(account).await?;
        let row: Option<(i32, i32)> = sqlx::query_as("SELECT CASE WHEN last_completed >= (clock_timestamp() AT TIME ZONE 'UTC')::date-1 THEN current_streak ELSE 0 END,best_streak FROM puzzles_streaks WHERE account_id=$1")
            .bind(account).fetch_optional(&self.pool).await?;
        Ok(
            row.map_or_else(Progress::default, |(current, best)| Progress {
                current,
                best,
            }),
        )
    }
}
