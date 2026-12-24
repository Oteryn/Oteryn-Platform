use super::names;
use crate::commands::{
    self, AccountState, AccountStateReader, Commands, Intent, Sex, Vocation, policy,
};
use crate::{lcfa, overview};
use oteryn_identity::accounts::{Account, Accounts};
use sqlx::{Acquire, PgConnection, PgPool, Postgres, Row, Transaction};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub enabled: bool,
    pub commands: commands::Settings,
}
impl Settings {
    pub fn configured() -> Self {
        let flag = |key| std::env::var(key).as_deref() == Ok("true");
        Self {
            enabled: flag("OTERYN_CHARACTER_CREATE_WEB_ENABLED"),
            commands: commands::Settings {
                enabled: flag("OTERYN_CHARACTER_COMMANDS_ENABLED"),
                create_enabled: flag("OTERYN_CHARACTER_COMMAND_CREATE_ENABLED"),
                vocationless_enabled: policy::enabled(),
                source_authority: std::env::var("OTERYN_CHARACTER_COMMAND_SOURCE_AUTHORITY")
                    .unwrap_or_default(),
                ..Default::default()
            },
        }
    }

    pub(crate) fn mounted(&self) -> bool {
        self.enabled && self.commands.enabled && self.commands.create_enabled
    }

    pub fn available(&self) -> bool {
        self.mounted() && self.commands.available()
    }
}
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid creation input")]
    Invalid,
    #[error("submission already used with different input")]
    SubmissionConflict,
    #[error("vocation choice does not match the world")]
    VocationMode,
    #[error("reserved name")]
    Reserved,
    #[error("name not allowed")]
    Blocked,
    #[error("duplicate character name")]
    Duplicate,
    #[error("creation unavailable")]
    Unavailable,
    #[error("account denied")]
    Denied,
    #[error("operation not found")]
    NotFound,
    #[error("rate limit reached")]
    Limited,
}
impl From<names::NameError> for Error {
    fn from(error: names::NameError) -> Self {
        match error {
            names::NameError::Invalid => Self::Invalid,
            names::NameError::Reserved => Self::Reserved,
            names::NameError::Blocked => Self::Blocked,
        }
    }
}
impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self::Unavailable
    }
}
impl From<commands::Error> for Error {
    fn from(error: commands::Error) -> Self {
        match error {
            commands::Error::BadInput => Self::Invalid,
            commands::Error::Conflict => Self::SubmissionConflict,
            commands::Error::Denied => Self::Denied,
            commands::Error::NotFound => Self::NotFound,
            _ => Self::Unavailable,
        }
    }
}
#[derive(Debug, Clone)]
pub struct World {
    pub id: Uuid,
    pub name: String,
    pub pvp: String,
    pub location: String,
    /// Game leaves the vocation to the player inside the game on this World.
    pub vocation_in_game: bool,
}
#[derive(Debug, Clone)]
pub struct Submission {
    pub id: Uuid,
    pub world: Uuid,
    pub name: String,
    /// Required: there is no default sex (#1937).
    pub sex: Sex,
    /// Required, or absent on a World that leaves the choice to the game.
    pub vocation: Option<Vocation>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Pending,
    Reconciling,
    Created(Uuid),
    Rejected(&'static str),
}
#[derive(Clone, Debug)]
pub struct Creation {
    pool: PgPool,
    settings: Settings,
    commands: Commands,
    #[cfg(test)]
    submission_barrier: Option<Arc<tokio::sync::Barrier>>,
}
/// Eligibility is deliberately separate from projections, which never authorize mutations.
struct Eligible(Uuid);
impl AccountStateReader for Eligible {
    async fn state(&self, account: Uuid) -> AccountState {
        if self.0 == account {
            AccountState::Eligible
        } else {
            AccountState::Unknown
        }
    }
}
impl Creation {
    pub fn new(pool: PgPool, settings: Settings) -> Self {
        Self {
            commands: Commands::new(pool.clone(), settings.commands.clone()),
            pool,
            settings,
            #[cfg(test)]
            submission_barrier: None,
        }
    }
    #[cfg(test)]
    pub(super) fn with_submission_barrier(mut self, barrier: Arc<tokio::sync::Barrier>) -> Self {
        self.submission_barrier = Some(barrier);
        self
    }
    pub fn available(&self) -> bool {
        self.settings.available()
    }
    pub(super) fn vocationless(&self) -> bool {
        self.settings.commands.vocationless_enabled
    }
    pub async fn eligible(&self, account: Uuid) -> Result<(), Error> {
        if account.get_version_num() != 7 {
            return Err(Error::Denied);
        }
        let mut conn = self.pool.acquire().await?;
        self.eligible_in(&mut conn, account).await.map(|_| ())
    }
    async fn eligible_in(&self, conn: &mut PgConnection, account: Uuid) -> Result<Account, Error> {
        if account.get_version_num() != 7 {
            return Err(Error::Denied);
        }
        let current = Accounts::find_by_id_in(conn, account).await?;
        match current {
            Some(current)
                if current.status == "active" || current.status == "pending_verification" =>
            {
                Ok(current)
            }
            _ => Err(Error::Denied),
        }
    }
    pub async fn limit(&self, account: Uuid, surface: &str) -> Result<(), Error> {
        let mut conn = self.pool.acquire().await?;
        self.limit_in(&mut conn, account, surface).await
    }
    pub(super) async fn limit_browser_read(
        &self,
        account: Uuid,
        session_hash: &[u8],
    ) -> Result<(), Error> {
        if !self.available() {
            return Err(Error::Unavailable);
        }
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
            .bind(account)
            .execute(&mut *tx)
            .await?;
        self.eligible_in(&mut tx, account).await?;
        let result = self.limit_in(&mut tx, account, "read").await;
        if !matches!(result, Ok(()) | Err(Error::Limited)) {
            return result;
        }
        if !oteryn_db::live_browser_session(&mut tx, account, session_hash).await? {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        result
    }
    async fn limit_in(
        &self,
        conn: &mut PgConnection,
        account: Uuid,
        surface: &str,
    ) -> Result<(), Error> {
        let maximum = if surface == "create" { 5 } else { 60 };
        let count: i32 = sqlx::query_scalar("INSERT INTO character_create_web_limits (account_id,surface,window_start,requests) VALUES ($1,$2,clock_timestamp(),1) ON CONFLICT (account_id,surface) DO UPDATE SET window_start=CASE WHEN character_create_web_limits.window_start <= clock_timestamp()-interval '1 minute' THEN clock_timestamp() ELSE character_create_web_limits.window_start END, requests=CASE WHEN character_create_web_limits.window_start <= clock_timestamp()-interval '1 minute' THEN 1 ELSE LEAST(character_create_web_limits.requests+1,1000000) END RETURNING requests")
            .bind(account).bind(surface).fetch_one(conn).await?;
        if count > maximum {
            return Err(Error::Limited);
        }
        Ok(())
    }
    pub async fn worlds(&self) -> Result<Vec<World>, Error> {
        if !self.available() {
            return Err(Error::Unavailable);
        }
        let mut conn = self.pool.acquire().await?;
        self.worlds_in(&mut conn).await
    }
    async fn worlds_in(&self, conn: &mut PgConnection) -> Result<Vec<World>, Error> {
        if !self.available() {
            return Err(Error::Unavailable);
        }
        // Registry metadata is advisory. Game rechecks world acceptance at execution.
        let query = if self.vocationless() {
            "SELECT w.id,w.name,w.pvp_type,w.location,
                    COALESCE(p.vocation_at_creation='FORBIDDEN',false) AS vocation_in_game
             FROM world_status w LEFT JOIN character_creation_policies p ON p.world_id=w.id
             ORDER BY w.name,w.id LIMIT 256"
        } else {
            "SELECT id,name,pvp_type,location,false AS vocation_in_game
             FROM world_status ORDER BY name,id LIMIT 256"
        };
        sqlx::query(query)
            .fetch_all(conn)
            .await?
            .into_iter()
            .map(|row| {
                Ok(World {
                    id: row.try_get("id")?,
                    name: row.try_get("name")?,
                    pvp: row
                        .try_get::<Option<String>, _>("pvp_type")?
                        .unwrap_or_default(),
                    location: row
                        .try_get::<Option<String>, _>("location")?
                        .unwrap_or_default(),
                    vocation_in_game: row.try_get("vocation_in_game")?,
                })
            })
            .collect()
    }
    pub async fn suggest(&self) -> Result<String, Error> {
        self.suggest_excluding(&HashSet::new()).await
    }

    pub(super) async fn suggest_for_account(&self, account: Uuid) -> Result<String, Error> {
        // The form can submit to any world, so exclude the account's names across worlds.
        let pending: Vec<Option<String>> = sqlx::query_scalar(
            "SELECT binding_json::jsonb->>'requested_name' FROM character_commands
             WHERE account_id=$1 AND command='CreateCharacter' AND state='PENDING'",
        )
        .bind(account)
        .fetch_all(&self.pool)
        .await?;
        let roster = self.current_roster(account).await.unwrap_or_default();
        let excluded = pending
            .into_iter()
            .flatten()
            .chain(roster.into_iter().map(|character| character.name))
            .map(|name| name.to_ascii_lowercase())
            .collect();
        self.suggest_excluding(&excluded).await
    }

    async fn suggest_excluding(&self, excluded: &HashSet<String>) -> Result<String, Error> {
        for _ in 0..16 {
            let candidate = names::suggestion();
            if !excluded.contains(&candidate.to_ascii_lowercase())
                && !self.reserved(&candidate).await?
            {
                return Ok(candidate);
            }
        }
        Err(Error::Unavailable)
    }
    async fn reserved(&self, name: &str) -> Result<bool, Error> {
        let mut conn = self.pool.acquire().await?;
        self.reserved_in(&mut conn, name).await
    }
    async fn reserved_in(&self, conn: &mut PgConnection, name: &str) -> Result<bool, Error> {
        Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM reserved_names WHERE name=lower($1) AND expires_at>clock_timestamp())")
            .bind(name).fetch_one(conn).await?)
    }
    pub async fn submit(
        &self,
        account: Uuid,
        session_hash: &[u8],
        input: Submission,
    ) -> Result<Uuid, Error> {
        let input = self.prepare(input)?;
        self.eligible(account).await?;
        let roster = self.current_roster(account).await;
        let mut tx = self.pool.begin().await?;
        // Let the saturation test fill the pool before any budget starts.
        #[cfg(test)]
        if let Some(barrier) = &self.submission_barrier {
            barrier.wait().await;
        }
        oteryn_db::transaction::arm_mutation_budget(&mut tx).await?;
        let result = self
            .submit_prepared_in(
                &mut tx,
                account,
                input,
                Some(roster.as_deref().unwrap_or_default()),
            )
            .await?;
        if !oteryn_db::live_browser_session(&mut tx, account, session_hash).await? {
            return Err(Error::Denied);
        }
        tx.commit().await?;
        result
    }

    /// Queue a signup character using the caller's transaction. New commands
    /// require a pending-verification account. An eligible account can replay
    /// the same submission after verification. The caller owns the commit or
    /// rollback of both the command and its admission charge.
    pub async fn submit_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        input: Submission,
    ) -> Result<Uuid, Error> {
        let input = self.prepare(input)?;
        self.submit_prepared_in(tx, account, input, None).await?
    }

    fn prepare(&self, mut input: Submission) -> Result<Submission, Error> {
        input.name = names::normalize(&input.name)?;
        if input.id.get_version_num() != 7 || input.world.get_version_num() != 7 {
            return Err(Error::Invalid);
        }
        if !self.available() {
            return Err(Error::Unavailable);
        }
        Ok(input)
    }

    // The inner result lets the browser commit an admitted attempt even when
    // the issuance savepoint was rolled back.
    async fn submit_prepared_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        input: Submission,
        roster: Option<&[lcfa::CharacterSummary]>,
    ) -> Result<Result<Uuid, Error>, Error> {
        // Serialize with identity changes. Keep this lock until the command is durable.
        let found: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM accounts WHERE id=$1 FOR NO KEY UPDATE")
                .bind(account)
                .fetch_optional(&mut **tx)
                .await?;
        if found.is_none() {
            return Err(Error::Denied);
        }
        let current = self.eligible_in(tx, account).await?;
        let name = input.name;
        let intent = Intent::Create {
            account_id: account,
            world_id: input.world,
            name: name.clone(),
            sex: input.sex,
            vocation: input.vocation,
        };
        let key = format!("web-create:{account}:{}", input.id);
        if let Some(status) = self.commands.replay_in(tx, input.id, &key, &intent).await? {
            return Ok(Ok(status.operation_id));
        }
        // The signup path has no active-account roster to check.
        if roster.is_none() && current.status != "pending_verification" {
            return Err(Error::Denied);
        }
        // After the replay lookup, so a request accepted earlier still answers.
        names::allowed(&name)?;
        self.limit_in(tx, account, "create").await?;
        // Issuance may fail, but an admitted attempt must remain charged. A
        // savepoint keeps admission durable without acquiring a nested connection.
        let mut issuance = tx.begin().await?;
        let result = async {
            let tx = &mut issuance;
            let worlds = self.worlds_in(tx).await?;
            let world = worlds
                .iter()
                .find(|world| world.id == input.world)
                .ok_or(Error::Invalid)?;
            // Game decides again; this only keeps the form and the World in step.
            if world.vocation_in_game != input.vocation.is_none() {
                return Err(Error::VocationMode);
            }
            if self.reserved_in(tx, &name).await? {
                return Err(Error::Reserved);
            }
            let duplicate_request: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1 FROM character_commands
                    WHERE account_id=$1 AND command='CreateCharacter' AND state='PENDING'
                    AND binding_json::jsonb->>'target_world_id'=$2
                    AND binding_json::jsonb->>'requested_name'=$3
                )",
            )
            .bind(account)
            .bind(input.world.to_string())
            .bind(&name)
            .fetch_one(&mut **tx)
            .await?;
            if duplicate_request
                || roster.unwrap_or_default().iter().any(|character| {
                    character.world_id.as_uuid() == input.world
                        && character.name.eq_ignore_ascii_case(&name)
                })
            {
                return Err(Error::Duplicate);
            }
            let status = self
                .commands
                .enqueue_in(tx, &Eligible(account), input.id, &key, intent)
                .await?;
            Ok(status.operation_id)
        }
        .await;
        if result.is_ok() {
            issuance.commit().await?;
        } else {
            issuance.rollback().await?;
        }
        Ok(result)
    }
    pub(super) async fn current_roster(
        &self,
        account: Uuid,
    ) -> Option<Vec<lcfa::CharacterSummary>> {
        roster(&self.pool, account, overview::configured_projection()).await
    }

    pub async fn status(&self, account: Uuid, operation: Uuid) -> Result<Outcome, Error> {
        if !self.available() {
            return Err(Error::Unavailable);
        }
        self.eligible(account).await?;
        self.limit(account, "read").await?;
        self.status_after_limit(account, operation).await
    }

    pub(super) async fn status_after_limit(
        &self,
        account: Uuid,
        operation: Uuid,
    ) -> Result<Outcome, Error> {
        let (receipt, current): (Option<String>, bool) = sqlx::query_as(
            r#"SELECT receipt_json, intent_json ~ '^\{"contract_version":[23],'
             FROM character_commands
             WHERE id=$1 AND account_id=$2 AND command='CreateCharacter'"#,
        )
        .bind(operation)
        .bind(account)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::NotFound)?;
        let Some(receipt) = receipt else {
            return Ok(if current {
                Outcome::Pending
            } else {
                Outcome::Reconciling
            });
        };
        let receipt: serde_json::Value =
            serde_json::from_str(&receipt).map_err(|_| Error::Unavailable)?;
        match (receipt["outcome"].as_str(), receipt["result_code"].as_str()) {
            (Some("COMMITTED"), Some("CHAR_CMD_OK")) => {
                let id = receipt["character_id"]
                    .as_str()
                    .and_then(|id| lcfa::CharacterId::parse(id).ok())
                    .ok_or(Error::Unavailable)?;
                Ok(Outcome::Created(id.as_uuid()))
            }
            (Some("REJECTED"), Some(code)) => Ok(Outcome::Rejected(match code {
                "CHAR_CMD_NAME_INVALID" => "name-invalid",
                "CHAR_CMD_NAME_UNAVAILABLE" => "name-unavailable",
                "CHAR_CMD_WORLD_NOT_ACCEPTED" => "world-rejected",
                "CHAR_CMD_ACCOUNT_CHARACTER_LIMIT" => "limit",
                "CHAR_CMD_ACCOUNT_NOT_ELIGIBLE" => "denied",
                "CHAR_CMD_INTENT_EXPIRED" => "expired",
                "CHAR_CMD_VOCATION_MODE_MISMATCH" => "vocation-changed",
                _ => "rejected",
            })),
            _ => Err(Error::Unavailable),
        }
    }
}

/// Uses the same live, account-scoped projection as the account overview.
async fn roster(
    pool: &PgPool,
    account: Uuid,
    settings: lcfa::Settings,
) -> Option<Vec<lcfa::CharacterSummary>> {
    let account = lcfa::AccountId::parse(&account.to_string()).ok()?;
    let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()?;
    let projection = lcfa::Projection::new(
        pool.clone(),
        settings,
        Arc::new(overview::Accounts(pool.clone())),
    );
    projection
        .list_characters(account, now)
        .await
        .ok()
        .filter(|view| view.state == lcfa::ReadState::Ready)
        .map(|view| view.characters)
}

pub(crate) async fn recent_requests(
    pool: &PgPool,
    account: Uuid,
) -> Result<Vec<(Uuid, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, intent_json::jsonb->>'requested_name'
         FROM character_commands WHERE account_id=$1 AND command='CreateCharacter'
         ORDER BY source_revision DESC LIMIT 10",
    )
    .bind(account)
    .fetch_all(pool)
    .await
}
