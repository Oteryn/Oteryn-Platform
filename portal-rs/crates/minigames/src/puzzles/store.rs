use super::*;
use oteryn_identity::accounts::{Account, Accounts};
use oteryn_world::{VersionStatus, WorldStore};
use sqlx::{PgConnection, postgres::PgRow};
use sqlx::{PgPool, Postgres, Row, Transaction};
use tokio::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Puzzles {
    pub(super) pool: PgPool,
    world: WorldStore,
    flags: Flags,
}
impl Puzzles {
    pub fn new(pool: PgPool, world: WorldStore, flags: Flags) -> Self {
        Self { pool, world, flags }
    }
    pub(super) fn enabled(&self) -> Result<(), Error> {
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
        Self::check_account(account)
    }
    fn check_account(account: Option<Account>) -> Result<(), Error> {
        if account.is_some_and(|account| {
            account.status == "active" && account.email_verified_at.is_some()
        }) {
            Ok(())
        } else {
            Err(Error::Forbidden)
        }
    }
    async fn visible(&self, definition: &Definition) -> Result<(), Error> {
        if self.sources_visible(definition, None).await? {
            Ok(())
        } else {
            Err(Error::Unavailable)
        }
    }
    async fn sources_visible(
        &self,
        definition: &Definition,
        mut connection: Option<&mut PgConnection>,
    ) -> Result<bool, Error> {
        definition.validate()?;
        // Released definitions keep their original version. Resolve every source
        // in the same current public catalogue, even if that version has rotated.
        let mut active_version = None;
        for choice in &definition.choices {
            let kind = &choice.source.kind;
            let key = &choice.source.key;
            let Some(entity) = (match connection.as_deref_mut() {
                Some(connection) => self.world.get_entity_using(connection, kind, key).await,
                None => self.world.get_entity(kind, key).await,
            })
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
    /// Create a slot as a trusted editorial service with publication authority.
    /// Staged replacement is handled by document publication.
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

    /// Lock the active world and UTC day on the caller's publication transaction.
    /// Staff entry points acquire this after the actor and before the RBAC fence.
    pub async fn lock_publication_day(
        connection: &mut PgConnection,
        day: Date,
    ) -> Result<(), sqlx::Error> {
        oteryn_db::mutation_budget(connection).await?;
        sqlx::query("SELECT version_id FROM world_active_version WHERE singleton FOR SHARE")
            .execute(&mut *connection)
            .await?;
        // Lock the date even when it has no slots. The subsequent INSERT sees
        // slots committed by the previous publisher before it released the lock.
        oteryn_db::mutation_budget(connection).await?;
        sqlx::query(
            "SELECT pg_advisory_xact_lock('puzzles_daily'::regclass::oid::int, $1::date - DATE '2000-01-01')",
        )
        .bind(day)
        .execute(connection)
        .await?;
        Ok(())
    }

    // At midnight, wait for any in-flight replacement before reading this day.
    // Release the date lock before taking world or account locks.
    async fn read_day(&self) -> Result<(sqlx::Transaction<'_, sqlx::Postgres>, Date), Error> {
        let deadline = crate::browser::landing_deadline();
        let mut tx = crate::browser::begin(&self.pool).await?;
        let day = Self::lock_read_day(&mut tx, deadline).await?;
        Ok((tx, day))
    }

    async fn utc_day(connection: &mut PgConnection) -> Result<Date, Error> {
        Ok(
            sqlx::query_scalar("SELECT (clock_timestamp() AT TIME ZONE 'UTC')::date")
                .fetch_one(connection)
                .await?,
        )
    }

    async fn lock_read_day(
        tx: &mut Transaction<'_, Postgres>,
        deadline: Instant,
    ) -> Result<Date, Error> {
        let mut day = Self::utc_day(tx).await?;
        loop {
            oteryn_db::check_deadline(deadline)?;
            sqlx::query(
                "SELECT pg_advisory_xact_lock_shared('puzzles_daily'::regclass::oid::int, $1::date - DATE '2000-01-01')",
            )
            .bind(day)
            .execute(&mut **tx)
            .await?;
            // The publication lock can wait across midnight. Read under the
            // new day's lock too, since that day may have its own publisher.
            let current_day = Self::utc_day(tx).await?;
            if current_day == day {
                return Ok(day);
            }
            day = current_day;
        }
    }

    pub(super) async fn insert_publication(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        day: Date,
        definition: &Definition,
        media: Option<Media>,
    ) -> Result<Uuid, Error> {
        Self::lock_publication_day(tx, day).await?;
        self.insert_daily(tx, day, definition, media, None).await
    }

    pub(super) async fn insert_daily(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        day: Date,
        definition: &Definition,
        media: Option<Media>,
        publication_id: Option<Uuid>,
    ) -> Result<Uuid, Error> {
        self.visible_locked(tx, definition, Some(definition.world_version))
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
        let result = sqlx::query("INSERT INTO puzzles_daily (id,day,kind,world_version,definition,image,publication_id) SELECT $1,$2,$3,$4,$5,$6,$7 WHERE $2 >= (clock_timestamp() AT TIME ZONE 'UTC')::date AND NOT EXISTS (SELECT 1 FROM puzzles_daily WHERE day=$2 AND world_version<>$4) ON CONFLICT (day,kind) DO NOTHING")
            .bind(id).bind(day).bind(definition.kind.key()).bind(definition.world_version)
            .bind(sqlx::types::Json(definition)).bind(media.map(|media| media.bytes)).bind(publication_id)
            .execute(&mut **tx).await?;
        if result.rows_affected() == 0 {
            return Err(Error::Conflict);
        }
        Ok(id)
    }
    pub async fn today(&self, account: Uuid) -> Result<Vec<Daily>, Error> {
        self.eligible(account).await?;
        let (mut tx, day) = self.read_day().await?;
        let rows = Self::today_rows(&mut *tx, account, day).await?;
        tx.commit().await?;
        self.daily_cards(rows, None)
            .await?
            .ok_or(Error::Unavailable)
    }
    pub(super) async fn landing(
        &self,
        account: Uuid,
        deadline: Instant,
    ) -> Result<(Vec<Daily>, Progress), Error> {
        self.enabled()?;
        oteryn_db::with_transaction_deadline(
            &self.pool,
            deadline,
            Duration::from_millis(500),
            Duration::from_secs(2),
            async |tx| {
                Self::check_account(Accounts::find_by_id_in(tx, account).await?)?;
                oteryn_db::check_deadline(deadline)?;
                // Take the same locks in the publisher's order before reading visible cards.
                sqlx::query(
                    "SELECT version_id FROM world_active_version WHERE singleton FOR SHARE",
                )
                .execute(&mut **tx)
                .await?;
                let day = Self::lock_read_day(tx, deadline).await?;
                let rows = Self::today_rows(&mut **tx, account, day).await?;
                // Saved progress stays visible when every scheduled card is hidden.
                let daily = self.daily_cards(rows, Some(tx)).await?.unwrap_or_default();
                oteryn_db::check_deadline(deadline)?;
                let progress = Self::progress_in(&mut **tx, account).await?;
                Ok((daily, progress))
            },
        )
        .await
    }
    async fn today_rows<'e>(
        executor: impl sqlx::PgExecutor<'e>,
        account: Uuid,
        day: Date,
    ) -> Result<Vec<PgRow>, Error> {
        // Query the UTC date the caller confirmed under its publication lock.
        Ok(sqlx::query("SELECT p.id,p.day,p.definition,p.image IS NOT NULL AS has_image,a.choice,a.correct FROM puzzles_daily p LEFT JOIN puzzles_answers a ON a.puzzle_id=p.id AND a.account_id=$1 WHERE p.day=$2 ORDER BY p.kind")
            .bind(account).bind(day).fetch_all(executor).await?)
    }
    async fn daily_cards(
        &self,
        rows: Vec<PgRow>,
        mut connection: Option<&mut PgConnection>,
    ) -> Result<Option<Vec<Daily>>, Error> {
        let has_scheduled_puzzles = !rows.is_empty();
        let mut daily = Vec::new();
        for row in rows {
            let definition: sqlx::types::Json<Definition> = row.try_get("definition")?;
            if !self
                .sources_visible(&definition, connection.as_deref_mut())
                .await?
            {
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
        // `None` means puzzles were scheduled but every card is hidden.
        if has_scheduled_puzzles && daily.is_empty() {
            return Ok(None);
        }
        Ok(Some(daily))
    }
    pub async fn image(&self, account: Uuid, id: Uuid) -> Result<Vec<u8>, Error> {
        self.eligible(account).await?;
        let (mut tx, day) = self.read_day().await?;
        let row = sqlx::query("SELECT definition,image FROM puzzles_daily WHERE id=$1 AND day=$2 AND day=(clock_timestamp() AT TIME ZONE 'UTC')::date")
            .bind(id).bind(day).fetch_optional(&mut *tx).await?.ok_or(Error::NotFound)?;
        tx.commit().await?;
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
        let (mut tx, day) = self.read_day().await?;
        let definition: sqlx::types::Json<Definition> = sqlx::query_scalar(
            "SELECT definition FROM puzzles_daily WHERE id=$1 AND day=$2 AND day=(clock_timestamp() AT TIME ZONE 'UTC')::date",
        ).bind(id).bind(day).fetch_optional(&mut *tx).await?.ok_or(Error::NotFound)?;
        tx.commit().await?;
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
        Self::progress_in(&self.pool, account).await
    }
    async fn progress_in<'e>(
        executor: impl sqlx::PgExecutor<'e>,
        account: Uuid,
    ) -> Result<Progress, Error> {
        let row: Option<(i32, i32)> = sqlx::query_as("SELECT CASE WHEN last_completed >= (clock_timestamp() AT TIME ZONE 'UTC')::date-1 THEN current_streak ELSE 0 END,best_streak FROM puzzles_streaks WHERE account_id=$1")
            .bind(account).fetch_optional(executor).await?;
        Ok(
            row.map_or_else(Progress::default, |(current, best)| Progress {
                current,
                best,
            }),
        )
    }
}
