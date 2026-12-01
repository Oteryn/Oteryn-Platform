use super::{Decision, Error, Features, Receipt, enforcement, valid_id};
use crate::appeals::{self, Status};
use crate::tickets::staff::notify;
use oteryn_admin::support::{Command, Error as StaffError};
use oteryn_admin::{
    audit::{self, AuditContext, Entry},
    rbac::{self, Authorizer, CheckContext, Permission},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

#[path = "enforcement_decisions.rs"]
mod enforcement_decisions;
pub use enforcement_decisions::{
    EnforcementAction, EnforcementTarget, EnforcementTerms, EnforcementVersion,
};

#[cfg(test)]
#[path = "staff_workflow_tests.rs"]
mod staff_workflow_tests;

#[derive(Debug, Clone)]
struct Accounts(PgPool);
impl rbac::AccountStateReader for Accounts {
    async fn state_in(
        &self,
        connection: &mut sqlx::PgConnection,
        account: Uuid,
    ) -> Result<rbac::AccountState, rbac::AccountStateUnavailable> {
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM accounts WHERE id=$1 FOR SHARE")
                .bind(account)
                .fetch_optional(connection)
                .await
                .map_err(|_| rbac::AccountStateUnavailable)?;
        Ok(match status.as_deref() {
            Some("active") => rbac::AccountState::Active,
            _ => rbac::AccountState::Unknown,
        })
    }
    async fn state(
        &self,
        account: Uuid,
    ) -> Result<rbac::AccountState, rbac::AccountStateUnavailable> {
        let status: Option<String> = sqlx::query_scalar("SELECT status FROM accounts WHERE id=$1")
            .bind(account)
            .fetch_optional(&self.0)
            .await
            .map_err(|_| rbac::AccountStateUnavailable)?;
        Ok(match status.as_deref() {
            Some("active") => rbac::AccountState::Active,
            _ => rbac::AccountState::Unknown,
        })
    }
}
#[derive(Debug, Clone)]
pub struct Service {
    pool: PgPool,
    features: Features,
    enforcement_profiles: super::enforcement::Profiles,
    staff_enforcement: enforcement::Settings,
    staff_policy_revision: Option<i64>,
    gm_profiles: enforcement::Profiles,
    legacy_character_enabled: bool,
}
impl Service {
    pub fn new(pool: PgPool, features: Features) -> Self {
        Self {
            pool,
            features,
            enforcement_profiles: enforcement::Profiles::default(),
            staff_enforcement: enforcement::Settings::default(),
            staff_policy_revision: None,
            gm_profiles: enforcement::Profiles::default(),
            legacy_character_enabled: false,
        }
    }

    pub(crate) fn with_staff_enforcement(
        mut self,
        settings: enforcement::Settings,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        self.staff_enforcement = settings;
        self.staff_policy_revision = enforcement::configured_policy_revision(lookup);
        self.legacy_character_enabled =
            lookup("PORTAL_STAFF_CHARACTER_ENFORCEMENT_ENABLED").as_deref() == Some("true");
        self
    }

    pub(crate) fn with_gm_profiles(mut self, profiles: enforcement::Profiles) -> Self {
        self.gm_profiles = profiles;
        self
    }

    fn staff_input(&self, context: CheckContext, request: Uuid) -> Result<(), Error> {
        if !self.features.sanctions {
            return Err(Error::Disabled);
        }
        if !context.require_staff_mfa || !context.mfa_verified {
            return Err(Error::Denied);
        }
        valid_id(context.account)?;
        valid_id(request)?;
        Ok(())
    }

    // Preserve admission/refusal order without retaining an actor SHARE lock
    // while waiting for the ordered domain locks. Recheck under RBAC below.
    async fn staff_preflight(&self, context: CheckContext, request: Uuid) -> Result<(), Error> {
        self.staff_input(context, request)?;
        let status: Option<String> = sqlx::query_scalar("SELECT status FROM accounts WHERE id=$1")
            .bind(context.account)
            .fetch_optional(&self.pool)
            .await?;
        if status.as_deref() != Some("active") {
            return Err(Error::Denied);
        }
        let authorizer = Authorizer::new(self.pool.clone(), Accounts(self.pool.clone()));
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            authorizer.check(context, Permission::ManageSupportEnforcement),
        )
        .await
        .map_err(|_| Error::Unavailable)??;
        Ok(())
    }

    async fn staff(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: CheckContext,
        request: Uuid,
    ) -> Result<(), Error> {
        self.staff_input(context, request)?;
        rbac::mutation_budget(tx).await?;
        // Same lock as the public RBAC mutation API: permission revocation cannot race approval.
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM accounts WHERE id=$1 FOR SHARE")
                .bind(context.account)
                .fetch_optional(&mut **tx)
                .await?;
        if status.as_deref() != Some("active") {
            return Err(Error::Denied);
        }
        let authorizer = Authorizer::new(self.pool.clone(), Accounts(self.pool.clone()));
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            authorizer.check_in(tx, context, Permission::ManageSupportEnforcement),
        )
        .await
        .map_err(|_| Error::Unavailable)??;
        Ok(())
    }

    pub async fn create(
        &self,
        context: CheckContext,
        request: Uuid,
        decision: Decision,
    ) -> Result<Receipt, Error> {
        decision.validate()?;
        self.staff_preflight(context, request).await?;
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        let auth = Authorizer::new(self.pool.clone(), Accounts(self.pool.clone()));
        rbac::authorize_mutation(
            &mut tx,
            &[context.account, decision.account],
            &auth,
            context,
            &[Permission::ManageSupportEnforcement],
        )
        .await?;
        self.staff(&mut tx, context, request).await?;
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM accounts WHERE id=$1 FOR UPDATE")
                .bind(decision.account)
                .fetch_optional(&mut *tx)
                .await?;
        if !matches!(status.as_deref(), Some("active" | "suspended")) {
            return Err(Error::Denied);
        }
        let pending = decision.expires_at_ms.is_none();
        let id = Uuid::now_v7();
        sqlx::query("INSERT INTO sanctions (id,account_id,category,status,public_reason,moderator_notes,effective_at,expires_at,created_by) VALUES ($1,$2,$3,$4,$5,$6,to_timestamp($7::bigint::double precision/1000),to_timestamp($8::bigint::double precision/1000),$9)")
            .bind(id).bind(decision.account).bind(decision.category.as_str())
            .bind(if pending { "pending" } else { "active" })
            .bind(decision.public_reason.trim()).bind(decision.moderator_notes.as_deref().map(str::trim).filter(|s| !s.is_empty()))
            .bind(decision.effective_at_ms).bind(decision.expires_at_ms).bind(context.account)
            .execute(&mut *tx).await?;
        record(
            &mut tx,
            context,
            request,
            id,
            "support.enforcement_created",
            Value::Null,
            json!({"account_id": decision.account.to_string(), "category": decision.category.as_str(), "pending": pending, "effective_at_ms": decision.effective_at_ms, "expires_at_ms": decision.expires_at_ms, "lock_version": 1}),
        )
        .await?;
        self.staff(&mut tx, context, request).await?;
        tx.commit().await?;
        Ok(Receipt {
            id,
            version: 1,
            pending,
        })
    }

    /// A pending permanent decision is immutable. Approval always addresses its exact version.
    pub async fn approve(
        &self,
        context: CheckContext,
        request: Uuid,
        id: Uuid,
        version: i64,
    ) -> Result<Receipt, Error> {
        self.transition(context, request, id, version, true).await
    }
    pub async fn revoke(
        &self,
        context: CheckContext,
        request: Uuid,
        id: Uuid,
        version: i64,
    ) -> Result<Receipt, Error> {
        self.transition(context, request, id, version, false).await
    }
    async fn transition(
        &self,
        context: CheckContext,
        request: Uuid,
        id: Uuid,
        version: i64,
        approve: bool,
    ) -> Result<Receipt, Error> {
        valid_id(id)?;
        if version < 1 || version == i64::MAX {
            return Err(Error::InvalidInput);
        }
        self.staff_preflight(context, request).await?;
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        // Lock target before the RBAC fence and sanction, matching ticket writes.
        let target: Uuid = sqlx::query_scalar("SELECT account_id FROM sanctions WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::NotFound)?;
        let auth = Authorizer::new(self.pool.clone(), Accounts(self.pool.clone()));
        rbac::authorize_mutation_with_resources(
            &mut tx,
            &[context.account, target],
            move |connection| {
                Box::pin(async move {
                    sqlx::query("SELECT id FROM sanctions WHERE id=$1 FOR UPDATE")
                        .bind(id)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            },
            &auth,
            context,
            &[Permission::ManageSupportEnforcement],
        )
        .await?;
        self.staff(&mut tx, context, request).await?;
        let target_status: String =
            sqlx::query_scalar("SELECT status FROM accounts WHERE id=$1 FOR UPDATE")
                .bind(target)
                .fetch_one(&mut *tx)
                .await?;
        if !matches!(target_status.as_str(), "active" | "suspended") {
            return Err(Error::Denied);
        }
        let row = sqlx::query(
            "SELECT status,created_by,lock_version,enforcement_profile FROM sanctions WHERE id=$1 FOR UPDATE",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        // Revalidate the durable session and grant after the sanction-row wait.
        self.staff(&mut tx, context, request).await?;
        if row
            .try_get::<Option<String>, _>("enforcement_profile")?
            .is_some()
        {
            return Err(Error::Denied);
        }
        let current: i64 = row.try_get("lock_version")?;
        if current != version {
            return Err(Error::Conflict);
        }
        let status: String = row.try_get("status")?;
        let creator: Uuid = row.try_get("created_by")?;
        if approve
            && (status != "pending" || !independent_approver(context.account, creator, target))
            || !approve && !matches!(status.as_str(), "pending" | "active" | "expired")
        {
            return Err(Error::Denied);
        }
        let next = if approve { "active" } else { "revoked" };
        sqlx::query("UPDATE sanctions SET status=$2,approved_by=CASE WHEN $3 THEN $4 ELSE approved_by END,lock_version=lock_version+1,updated_at=clock_timestamp() WHERE id=$1")
            .bind(id).bind(next).bind(approve).bind(context.account).execute(&mut *tx).await?;
        record(
            &mut tx,
            context,
            request,
            id,
            if approve {
                "support.enforcement_approved"
            } else {
                "support.enforcement_revoked"
            },
            json!({"status": status, "lock_version": version}),
            json!({"status": next, "lock_version": version + 1}),
        )
        .await?;
        self.staff(&mut tx, context, request).await?;
        tx.commit().await?;
        Ok(Receipt {
            id,
            version: version + 1,
            pending: false,
        })
    }
}
fn independent_approver(actor: Uuid, creator: Uuid, target: Uuid) -> bool {
    actor != creator && actor != target
}

async fn record(
    tx: &mut Transaction<'_, Postgres>,
    context: CheckContext,
    request: Uuid,
    id: Uuid,
    action: &str,
    before: Value,
    after: Value,
) -> Result<(), Error> {
    audit::append(
        tx,
        Entry {
            context: AuditContext {
                actor: Some(context.account),
                request_id: request,
            },
            action,
            target: &id.to_string(),
            before,
            after,
        },
    )
    .await?;
    Ok(())
}

impl Service {
    /// Allocate and record one authorized intent. The caller owns commit/rollback
    /// and must include its decision, audit and outbox in this same transaction.
    /// This low-level API performs no staff authorization or external effects.
    pub async fn allocate_and_record(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        intent: &super::SanctionIntent,
    ) -> Result<super::SanctionReceipt, Error> {
        let current = self.lock_revision(tx, intent.account).await?;
        if current == super::MAX_SANCTION_REVISION {
            return Err(Error::RevisionExhausted);
        }
        self.record_locked(tx, intent, current + 1, current).await
    }

    /// Record an explicitly supplied next revision, or replay identical intent.
    /// Gaps, stale revisions and conflicting replays never change stored state.
    pub async fn record_at_revision(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        intent: &super::SanctionIntent,
        revision: i64,
    ) -> Result<super::SanctionReceipt, Error> {
        if !(1..=super::MAX_SANCTION_REVISION).contains(&revision) {
            return Err(Error::InvalidInput);
        }
        let current = self.lock_revision(tx, intent.account).await?;
        self.record_locked(tx, intent, revision, current).await
    }

    async fn lock_revision(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
    ) -> Result<i64, Error> {
        if !self.features.sanctions {
            return Err(Error::Disabled);
        }
        valid_id(account)?;
        // Match admission's account lock before taking the counter row lock.
        let exists: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
                .bind(account)
                .fetch_optional(&mut **tx)
                .await?;
        exists.ok_or(Error::NotFound)?;
        sqlx::query(
            "INSERT INTO support_sanction_counters(account_id) VALUES ($1) ON CONFLICT DO NOTHING",
        )
        .bind(account)
        .execute(&mut **tx)
        .await?;
        Ok(sqlx::query_scalar(
            "SELECT revision FROM support_sanction_counters WHERE account_id=$1 FOR UPDATE",
        )
        .bind(account)
        .fetch_one(&mut **tx)
        .await?)
    }

    async fn record_locked(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        intent: &super::SanctionIntent,
        revision: i64,
        current: i64,
    ) -> Result<super::SanctionReceipt, Error> {
        use super::SanctionAction;
        valid_id(intent.sanction_id)?;
        if let Some(character) = intent.character {
            valid_id(character)?;
        }
        let encoded = serde_json::to_value(intent).map_err(|_| Error::InvalidInput)?;
        let receipt = super::SanctionReceipt {
            sanction_id: intent.sanction_id,
            revision,
        };
        let previous: Option<Value> = sqlx::query_scalar(
            "SELECT intent FROM support_sanction_revisions WHERE account_id=$1 AND revision=$2",
        )
        .bind(intent.account)
        .bind(revision)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some(previous) = previous {
            if previous != encoded {
                return Err(Error::RevisionConflict);
            }
            if revision < current {
                return Err(Error::StaleRevision);
            }
            return Ok(receipt);
        }
        if revision <= current {
            return Err(Error::StaleRevision);
        }
        if revision != current + 1 {
            return Err(Error::InvalidInput);
        }
        let (kind, active, expiry) = match intent.action {
            SanctionAction::Ban { expires_at_ms } => ("ban", true, expires_at_ms),
            SanctionAction::Unban => ("ban", false, None),
            SanctionAction::Namelock { expires_at_ms } => ("namelock", true, expires_at_ms),
            SanctionAction::LiftNamelock => ("namelock", false, None),
            SanctionAction::Warning => ("warning", true, None),
            SanctionAction::Notation => ("notation", true, None),
        };
        if kind == "namelock" && intent.character.is_none()
            || matches!(kind, "ban" | "warning") && intent.character.is_some()
        {
            return Err(Error::InvalidInput);
        }
        let decision_at: time::OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut **tx)
            .await?;
        let expires_at = expiry
            .map(|ms| time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000))
            .transpose()
            .map_err(|_| Error::InvalidInput)?;
        if expires_at.is_some_and(|end| end <= decision_at) {
            return Err(Error::InvalidInput);
        }
        let identity = sqlx::query("SELECT account_id,kind,character_id FROM support_sanction_identities WHERE sanction_id=$1")
            .bind(intent.sanction_id).fetch_optional(&mut **tx).await?;
        if let Some(identity) = identity {
            if identity.try_get::<Uuid, _>("account_id")? != intent.account
                || identity.try_get::<String, _>("kind")? != kind
                || identity.try_get::<Option<Uuid>, _>("character_id")? != intent.character
            {
                return Err(Error::Conflict);
            }
        } else {
            if !active {
                return Err(Error::NotFound);
            }
            sqlx::query("INSERT INTO support_sanction_identities(sanction_id,account_id,kind,character_id) VALUES ($1,$2,$3,$4)")
                .bind(intent.sanction_id).bind(intent.account).bind(kind).bind(intent.character)
                .execute(&mut **tx).await?;
        }
        // Game latches revocation per stream identity. A lifted ban or namelock
        // must be issued as a new sanction, even before public metadata exists.
        // Expired namelocks also latch revocation when the export is polled.
        if active && matches!(kind, "ban" | "namelock") {
            let lifted: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM support_sanction_revisions WHERE sanction_id=$1 AND NOT active) OR ($2 AND COALESCE((SELECT expires_at<=$3 FROM support_sanction_revisions WHERE sanction_id=$1 ORDER BY revision DESC LIMIT 1),false))")
                .bind(intent.sanction_id).bind(kind == "namelock").bind(decision_at).fetch_one(&mut **tx).await?;
            if lifted {
                return Err(Error::Conflict);
            }
        }
        sqlx::query("INSERT INTO support_sanction_revisions(account_id,revision,sanction_id,intent,active,decision_at,expires_at) VALUES ($1,$2,$3,$4,$5,$6,$7)")
            .bind(intent.account).bind(revision).bind(intent.sanction_id).bind(encoded).bind(active).bind(decision_at).bind(expires_at)
            .execute(&mut **tx).await?;
        sqlx::query("UPDATE support_sanction_counters SET revision=$2 WHERE account_id=$1")
            .bind(intent.account)
            .bind(revision)
            .execute(&mut **tx)
            .await?;
        Ok(receipt)
    }

    /// Latest state per stable sanction, evaluated using one database statement's
    /// time. Expired restrictions cannot reappear through delayed older revisions.
    pub async fn effective_state(
        &self,
        connection: &mut sqlx::PgConnection,
        account: Uuid,
        character: Option<Uuid>,
    ) -> Result<super::EffectiveState, Error> {
        if !self.features.sanctions {
            return Err(Error::Disabled);
        }
        valid_id(account)?;
        if let Some(character) = character {
            valid_id(character)?;
        }
        let rows = sqlx::query("WITH latest AS (SELECT DISTINCT ON (sanction_id) sanction_id,revision,active,expires_at FROM support_sanction_revisions WHERE account_id=$1 ORDER BY sanction_id,revision DESC) SELECT c.revision AS account_revision,l.sanction_id,l.revision,l.expires_at,i.kind FROM support_sanction_counters c LEFT JOIN (latest l JOIN support_sanction_identities i ON i.sanction_id=l.sanction_id) ON l.active AND (l.expires_at IS NULL OR l.expires_at > statement_timestamp()) AND (i.kind='ban' OR (i.kind='namelock' AND i.character_id=$2)) WHERE c.account_id=$1 ORDER BY l.revision LIMIT 1001")
            .bind(account).bind(character).fetch_all(connection).await?;
        if rows.len() > 1000 {
            return Err(Error::Conflict);
        }
        let mut state = super::EffectiveState::default();
        for row in rows {
            state.revision = row.try_get("account_revision")?;
            if let Some(sanction_id) = row.try_get::<Option<Uuid>, _>("sanction_id")? {
                let expiry: Option<time::OffsetDateTime> = row.try_get("expires_at")?;
                let entry = super::EffectiveSanction {
                    sanction_id,
                    revision: row.try_get("revision")?,
                    expires_at_ms: expiry.map(|t| (t.unix_timestamp_nanos() / 1_000_000) as i64),
                };
                match row.try_get::<String, _>("kind")?.as_str() {
                    "ban" => state.bans.push(entry),
                    "namelock" => state.namelocks.push(entry),
                    _ => return Err(Error::InvalidInput),
                }
            }
        }
        Ok(state)
    }
}

fn text_digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

impl Service {
    /// Caller commits the decision, returned audit diff, notifications and any
    /// eligible game command together.
    pub async fn staff_apply(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: CheckContext,
        binding: (Uuid, i64),
        command: &Command,
        notifications: &oteryn_notify::Notifications,
    ) -> Result<(Value, Value), StaffError> {
        let actor = context.account;
        let (id, version) = binding;
        valid_id(id).map_err(|_| StaffError::Invalid)?;
        if version < 1
            || version
                .checked_add(1 + i64::from(matches!(command, Command::Appeal { .. })))
                .is_none()
        {
            return Err(StaffError::Invalid);
        }

        command.validate()?;
        if !self.features.sanctions {
            return Err(StaffError::NotFound);
        }
        rbac::mutation_budget(tx)
            .await
            .map_err(|_| StaffError::Unavailable)?;
        let target = match command {
            Command::Sanction {
                create: true,
                target,
                ..
            }
            | Command::CharacterSanction {
                create: true,
                target,
                ..
            } => *target,
            _ => sqlx::query_scalar(
                "SELECT account_id FROM support_staff_sanction_queue WHERE id=$1",
            )
            .bind(id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(|_| StaffError::Unavailable)?
            .ok_or(StaffError::NotFound)?,
        };
        let authorizer = Authorizer::new(
            self.pool.clone(),
            oteryn_admin::web::PortalIdentity::configured(self.pool.clone()),
        );
        rbac::authorize_mutation(
            tx,
            &[actor, target],
            &authorizer,
            context,
            &[Permission::Access, Permission::ManageSupportEnforcement],
        )
        .await
        .map_err(|error| match error {
            rbac::Error::Storage(_) => StaffError::Unavailable,
            _ => StaffError::Denied,
        })?;
        for permission in [Permission::Access, Permission::ManageSupportEnforcement] {
            authorizer
                .check_in(tx, context, permission)
                .await
                .map_err(|error| match error {
                    rbac::Error::Storage(_) => StaffError::Unavailable,
                    _ => StaffError::Denied,
                })?;
        }
        let state: Option<String> =
            sqlx::query_scalar("SELECT status FROM accounts WHERE id=$1 FOR UPDATE")
                .bind(target)
                .fetch_optional(&mut **tx)
                .await
                .map_err(|_| StaffError::Unavailable)?;
        if !matches!(state.as_deref(), Some("active" | "suspended")) {
            return Err(StaffError::Denied);
        }
        if let Command::CharacterSanction { .. } = command {
            if !self.legacy_character_enabled {
                return Err(StaffError::NotFound);
            }
            return self
                .save_legacy_character(tx, (id, target, version), command, notifications)
                .await;
        }
        let current: Option<StaffSanction> = sqlx::query_as(
            "SELECT status,lock_version,category,
                    floor(extract(epoch FROM effective_at)*1000)::bigint AS effective_at_ms,
                    floor(extract(epoch FROM expires_at)*1000)::bigint AS expires_at_ms,
                    created_by,public_reason,enforcement_profile
             FROM sanctions WHERE id=$1 AND account_id=$2 FOR UPDATE",
        )
        .bind(id)
        .bind(target)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|_| StaffError::Unavailable)?;
        // Bind staff decisions to both the sanction and the appeal they viewed.
        // Player acknowledgements/resubmissions advance only the workflow counter.
        let workflow: Option<(String,i64)> = sqlx::query_as("SELECT status,version FROM support_appeal_workflows WHERE sanction_id=$1 AND owner_id=$2 FOR UPDATE")
            .bind(id).bind(target).fetch_optional(&mut **tx).await.map_err(|_|StaffError::Unavailable)?;
        if current.is_none() && !matches!(command, Command::Sanction { create: true, .. }) {
            return self
                .apply_character_sanction(
                    tx,
                    context,
                    (id, target, version),
                    workflow,
                    command,
                    notifications,
                )
                .await;
        }
        if let Some(row) = &current {
            let shown = row
                .lock_version
                .checked_add(workflow.as_ref().map_or(1, |w| w.1) - 1)
                .ok_or(StaffError::Conflict)?;
            if shown != version {
                return Err(StaffError::Conflict);
            }
        }
        let before = current.as_ref().map_or(Value::Null, |row| {
            json!({
                "status":row.status,"lock_version":version,"sanction_version":row.lock_version,
                "appeal_version":workflow.as_ref().map(|w|w.1),"category":row.category,
                "effective_at_ms":row.effective_at_ms,"expires_at_ms":row.expires_at_ms
            })
        });
        let mut notify_player = true;
        let next = match command {
            Command::Sanction {
                create,
                status,
                target: submitted,
                category,
                public_reason,
                moderator_notes,
                effective_at,
                expires_at,
            } => {
                if *submitted != target {
                    return Err(StaffError::Invalid);
                }
                let decision = Decision {
                    account: target,
                    category: super::Category::parse(category).map_err(|_| StaffError::Invalid)?,
                    public_reason: public_reason.clone(),
                    moderator_notes: Some(moderator_notes.clone()),
                    effective_at_ms: effective_at.checked_mul(1000).ok_or(StaffError::Invalid)?,
                    expires_at_ms: expiry_ms(*expires_at)?,
                };
                decision.validate().map_err(|_| StaffError::Invalid)?;
                if *create {
                    if current.is_some()
                        || enforcement_decisions::enforcement_owner(tx, id)
                            .await
                            .map_err(|_| StaffError::Unavailable)?
                            .is_some()
                        || sqlx::query_scalar::<_, bool>(
                            "SELECT EXISTS(SELECT 1 FROM support_sanction_export_revisions WHERE sanction_stream_id=$1)",
                        )
                        .bind(id)
                        .fetch_one(&mut **tx)
                        .await
                        .map_err(|_| StaffError::Unavailable)?
                    {
                        return Err(StaffError::Conflict);
                    }
                    if version != 1
                        || status != "active"
                        || expires_at.is_some_and(|expires| {
                            !oteryn_admin::support::valid_sanction_duration(
                                expires.saturating_sub(*effective_at),
                            )
                        })
                    {
                        return Err(StaffError::Invalid);
                    }
                    command.transition("absent")?;
                    let initial_status = if decision.expires_at_ms.is_none() {
                        "pending"
                    } else {
                        "active"
                    };
                    sqlx::query("INSERT INTO sanctions(id,account_id,category,status,public_reason,moderator_notes,effective_at,expires_at,created_by) VALUES($1,$2,$3,$4,$5,nullif(btrim($6),''),to_timestamp($7::bigint::double precision/1000),to_timestamp($8::bigint::double precision/1000),$9)")
                        .bind(id).bind(target).bind(category).bind(initial_status).bind(public_reason.trim()).bind(moderator_notes).bind(decision.effective_at_ms).bind(decision.expires_at_ms).bind(actor).execute(&mut **tx).await.map_err(|_|StaffError::Unavailable)?;
                    notify_player = initial_status == "active";
                    if notify_player {
                        register_appeal(tx, id, target).await?;
                    }
                    initial_status.to_owned()
                } else {
                    let row = current.as_ref().ok_or(StaffError::NotFound)?;
                    if row.enforcement_profile.is_some() {
                        return Err(StaffError::Conflict);
                    }
                    command.transition(&row.status)?;
                    // Decisions cannot be retargeted, reclassified, rescheduled or revived.
                    // A replacement decision gets a new identity through create.
                    if row.category != *category
                        || (status == "active"
                            && (row.effective_at_ms / 1000 != *effective_at
                                || row.expires_at_ms.map(|time| time / 1000) != *expires_at))
                    {
                        return Err(StaffError::Invalid);
                    }
                    if (matches!(row.status.as_str(), "revoked" | "expired") && *status != row.status)
                        || (status == "expired"
                            && !sqlx::query_scalar::<_, bool>(
                                "SELECT COALESCE(expires_at<=clock_timestamp(),false) FROM sanctions WHERE id=$1",
                            )
                            .bind(id)
                            .fetch_one(&mut **tx)
                            .await
                            .map_err(|_| StaffError::Unavailable)?)
                    {
                        return Err(StaffError::Conflict);
                    }
                    sqlx::query("UPDATE sanctions SET status=$2,public_reason=$3,moderator_notes=nullif(btrim($4),''),lock_version=lock_version+1,updated_at=clock_timestamp() WHERE id=$1").bind(id).bind(status).bind(public_reason.trim()).bind(moderator_notes).execute(&mut **tx).await.map_err(|_|StaffError::Unavailable)?;
                    status.clone()
                }
            }
            Command::ApproveSanction => {
                let row = current.as_ref().ok_or(StaffError::NotFound)?;
                command.transition(&row.status)?;
                if !independent_approver(actor, row.created_by, target) {
                    return Err(StaffError::Denied);
                }
                if row.expires_at_ms.is_some() {
                    return Err(StaffError::Conflict);
                }
                sqlx::query("UPDATE sanctions SET status='active',approved_by=$2,lock_version=lock_version+1,updated_at=clock_timestamp() WHERE id=$1")
                    .bind(id).bind(actor).execute(&mut **tx).await.map_err(|_|StaffError::Unavailable)?;
                if workflow.is_none() {
                    register_appeal(tx, id, target).await?;
                }
                "active".to_owned()
            }
            Command::Appeal { appeal_status, .. } => {
                let row = current.as_ref().ok_or(StaffError::NotFound)?;
                if row.status == "pending" {
                    return Err(StaffError::Conflict);
                }
                let workflow = workflow.as_ref().ok_or(StaffError::NotFound)?;
                let gm_accept = row.enforcement_profile.is_some() && appeal_status == "accepted";
                if gm_accept {
                    let game_authorizer = authorizer.with_game_flags(rbac::GamePermissionFlags {
                        enabled: true,
                        deploy: false,
                    });
                    for permission in [
                        Permission::GameSanctionRead,
                        Permission::GameSanctionEnforce,
                    ] {
                        game_authorizer
                            .check_in(tx, context, permission)
                            .await
                            .map_err(|error| match error {
                                rbac::Error::Storage(_) => StaffError::Unavailable,
                                _ => StaffError::Denied,
                            })?;
                    }
                    require_appeal_step_up(tx, context).await?;
                    // Observe the restore fence before the appeal's trigger publishes N009.
                    enforcement::lock_ownership(tx)
                        .await
                        .map_err(|_| StaffError::Unavailable)?;
                }
                let history = decide_staff_appeal(tx, id, target, workflow, command).await?;
                let next = if history.status == Status::Accepted {
                    if row.enforcement_profile.is_some() {
                        self.revoke_gm_appeal(tx, context, id, target).await?;
                    }
                    "revoked"
                } else {
                    &row.status
                };
                sqlx::query("UPDATE sanctions SET status=$2,lock_version=lock_version+1,updated_at=clock_timestamp() WHERE id=$1").bind(id).bind(next).execute(&mut **tx).await.map_err(|_|StaffError::Unavailable)?;
                next.to_owned()
            }
            _ => return Err(StaffError::Invalid),
        };
        let body = match command {
            Command::Sanction { public_reason, .. } => public_reason.trim().to_owned(),
            Command::ApproveSanction => current
                .as_ref()
                .ok_or(StaffError::NotFound)?
                .public_reason
                .clone(),
            Command::Appeal { appeal_outcome, .. } => appeal_outcome.trim().to_owned(),
            _ => return Err(StaffError::Invalid),
        };
        if notify_player {
            notify(tx, notifications, target, |locale| {
                if let Command::Appeal { appeal_status, .. } = command {
                    let locale = crate::reports::web::Locale::from(locale);
                    format!("{}: {}", locale.text(appeal_status), body)
                } else {
                    body
                }
            })
            .await?;
        }
        let (category, effective_at_ms, expires_at_ms) = if let Some(row) = &current {
            (
                row.category.as_str(),
                row.effective_at_ms,
                row.expires_at_ms,
            )
        } else if let Command::Sanction {
            category,
            effective_at,
            expires_at,
            ..
        } = command
        {
            (
                category.as_str(),
                effective_at.checked_mul(1000).ok_or(StaffError::Invalid)?,
                expiry_ms(*expires_at)?,
            )
        } else {
            return Err(StaffError::Invalid);
        };
        let appeal_status = match command {
            Command::Appeal { appeal_status, .. } => Some(appeal_status.as_str()),
            _ => Some(workflow.as_ref().map_or("none", |w| w.0.as_str())),
        };
        let (public_reason, moderator_notes): (String, Option<String>) =
            sqlx::query_as("SELECT public_reason,moderator_notes FROM sanctions WHERE id=$1")
                .bind(id)
                .fetch_one(&mut **tx)
                .await
                .map_err(|_| StaffError::Unavailable)?;
        Ok((
            before,
            json!({
                "status": next,
                "account_id": target,
                "category": category,
                "effective_at_ms": effective_at_ms,
                "expires_at_ms": expires_at_ms,
                "appeal_status": appeal_status,
                "lock_version": if current.is_none() { 1 } else { version+1+i64::from(matches!(command, Command::Appeal { .. })) },
                "public_reason_sha256": text_digest(&public_reason),
                "moderator_notes_sha256": moderator_notes.as_deref().map(text_digest),
            }),
        ))
    }

    async fn save_legacy_character(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        (id, owner, version): (Uuid, Uuid, i64),
        command: &Command,
        notifications: &oteryn_notify::Notifications,
    ) -> Result<(Value, Value), StaffError> {
        let Command::CharacterSanction {
            create,
            status,
            target,
            character_id,
            profile,
            public_reason,
            moderator_notes,
            effective_at,
            expires_at,
        } = command
        else {
            return Err(StaffError::Invalid);
        };
        let reason = public_reason.trim();
        let kind = match profile {
            oteryn_admin::support::EnforcementProfile::Mute => 1,
            oteryn_admin::support::EnforcementProfile::Jail => 2,
        };
        let revoked = status == "revoked";
        if *target != owner
            || !matches!(status.as_str(), "active" | "revoked")
            || !super::export::valid_reason(reason)
        {
            return Err(StaffError::Invalid);
        }
        // New decisions and edits bind to the current owner; lifting an old
        // restriction uses its immutable identity even after a transfer.
        if !revoked {
            enforcement::prove_ownership(tx, owner, *character_id)
                .await
                .map_err(|_| StaffError::Denied)?;
        }
        let ends_at_ms = expires_at.checked_mul(1000).ok_or(StaffError::Invalid)?;
        let starts_at_ms = effective_at.checked_mul(1000).ok_or(StaffError::Invalid)?;
        let workflow: Option<(String, i64)> = sqlx::query_as(
            "SELECT status,version FROM support_appeal_workflows WHERE sanction_id=$1 AND owner_id=$2 FOR UPDATE",
        ).bind(id).bind(owner).fetch_optional(&mut **tx).await.map_err(|_| StaffError::Unavailable)?;
        sqlx::query(
            "SELECT position FROM support_sanction_export_counter WHERE singleton FOR UPDATE",
        )
        .execute(&mut **tx)
        .await
        .map_err(|_| StaffError::Unavailable)?;
        let now: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint")
                .fetch_one(&mut **tx)
                .await
                .map_err(|_| StaffError::Unavailable)?;
        if !revoked && ends_at_ms <= now {
            return Err(StaffError::Invalid);
        }
        let (reserved, game_backed): (bool, bool) = sqlx::query_as(
            "SELECT EXISTS (SELECT 1 FROM sanctions WHERE id=$1 UNION ALL
                            SELECT 1 FROM support_enforcement_decisions WHERE id=$1 UNION ALL
                            SELECT 1 FROM support_sanction_identities WHERE sanction_id=$1),
                    EXISTS (SELECT 1 FROM support_enforcement_commands WHERE sanction_stream_id=$1)",
        ).bind(id).fetch_one(&mut **tx).await.map_err(|_| StaffError::Unavailable)?;
        if reserved || game_backed {
            return Err(StaffError::Conflict);
        }
        let (before, appeal_status, appeal_version, reason_code) = if *create {
            let used: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM support_appeal_workflows WHERE sanction_id=$1 UNION ALL
                                SELECT 1 FROM support_sanction_export_revisions WHERE sanction_stream_id=$1)",
            ).bind(id).fetch_one(&mut **tx).await.map_err(|_| StaffError::Unavailable)?;
            if used || version != 1 || revoked {
                return Err(StaffError::Conflict);
            }
            appeals::Appeals { enabled: true }
                .register(tx, id, owner)
                .await
                .map_err(|_| StaffError::Unavailable)?;
            (Value::Null, "none".to_owned(), 1, 7)
        } else {
            let (appeal_status, appeal_version) = workflow.ok_or(StaffError::NotFound)?;
            let row = StaffCharacterSanction::latest(tx, id, owner).await?;
            if row.display_version(appeal_version)? != version
                || row.revoked
                || (!revoked && row.ends_at_ms <= now)
                || row.character_id != *character_id
                || row.kind != kind
                || (revoked
                    && (row.starts_at_ms != starts_at_ms
                        || row.ends_at_ms != ends_at_ms
                        || row.reason_text != reason))
            {
                return Err(StaffError::Conflict);
            }
            (
                row.audit(&appeal_status, appeal_version)?,
                appeal_status,
                appeal_version,
                u16::try_from(row.reason_code).map_err(|_| StaffError::Unavailable)?,
            )
        };
        super::export::EnforcementRevision {
            account_id: owner,
            character_id: *character_id,
            kind,
            starts_at_ms,
            ends_at_ms,
            revoked,
        }
        .append(tx, id, reason_code, reason)
        .await
        .map_err(|_| StaffError::Unavailable)?;
        sqlx::query(
            "INSERT INTO support_legacy_character_sanction_notes (sanction_id,owner_id,moderator_notes)
             VALUES ($1,$2,nullif($3,'')) ON CONFLICT (sanction_id)
             DO UPDATE SET moderator_notes=EXCLUDED.moderator_notes",
        ).bind(id).bind(owner).bind(moderator_notes.trim()).execute(&mut **tx)
            .await.map_err(|_| StaffError::Unavailable)?;
        let next = StaffCharacterSanction::latest(tx, id, owner).await?;
        notify(tx, notifications, owner, |locale| {
            let locale = crate::reports::web::Locale::from(locale);
            format!("{}: {reason}", locale.text(status))
        })
        .await?;
        let mut after = next.audit(&appeal_status, appeal_version)?;
        after["character_id"] = json!(character_id);
        after["profile"] = json!(profile.as_str());
        after["public_reason_sha256"] = json!(text_digest(reason));
        after["moderator_notes_sha256"] = json!(text_digest(moderator_notes.trim()));
        Ok((before, after))
    }

    async fn apply_character_sanction(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: CheckContext,
        (id, target, version): (Uuid, Uuid, i64),
        workflow: Option<(String, i64)>,
        command: &Command,
        notifications: &oteryn_notify::Notifications,
    ) -> Result<(Value, Value), StaffError> {
        let workflow = workflow.ok_or(StaffError::NotFound)?;
        // Hold the N009 publication fence while checking the displayed version.
        // The account and appeal row are locked before joining this fence.
        sqlx::query(
            "SELECT position FROM support_sanction_export_counter WHERE singleton FOR UPDATE",
        )
        .execute(&mut **tx)
        .await
        .map_err(|_| StaffError::Unavailable)?;
        let row = StaffCharacterSanction::latest(tx, id, target).await?;
        if row.display_version(workflow.1)? != version {
            return Err(StaffError::Conflict);
        }
        let (appeal_status, appeal_version, revoke, label, body) = match command {
            Command::Appeal {
                appeal_status,
                appeal_outcome,
            } => {
                let history = decide_staff_appeal(tx, id, target, &workflow, command).await?;
                (
                    appeal_status.as_str(),
                    history.version,
                    history.status == Status::Accepted,
                    appeal_status.as_str(),
                    appeal_outcome.trim(),
                )
            }
            Command::Sanction {
                create: false,
                status,
                target: submitted,
                category,
                public_reason,
                moderator_notes,
                effective_at,
                expires_at,
            } if status == "revoked" => {
                if row.revoked {
                    return Err(StaffError::Conflict);
                }
                if *submitted != target
                    || category != "restriction"
                    || public_reason.trim() != row.reason_text
                    || !moderator_notes.trim().is_empty()
                    || *effective_at != row.starts_at_ms / 1000
                    || *expires_at != Some(row.ends_at_ms / 1000)
                {
                    return Err(StaffError::Invalid);
                }
                sqlx::query("SELECT support_sanction_export_append($1,$2,$3,$4,$5,$6,$7,$8,true)")
                    .bind(id)
                    .bind(target)
                    .bind(row.character_id)
                    .bind(row.kind)
                    .bind(row.reason_code)
                    .bind(&row.reason_text)
                    .bind(row.starts_at_ms)
                    .bind(row.ends_at_ms)
                    .execute(&mut **tx)
                    .await
                    .map_err(|_| StaffError::Unavailable)?;
                (
                    workflow.0.as_str(),
                    workflow.1,
                    true,
                    "revoked",
                    row.reason_text.as_str(),
                )
            }
            _ => return Err(StaffError::Conflict),
        };
        let next = StaffCharacterSanction::latest(tx, id, target).await?;
        if revoke && !row.revoked {
            if !next.revoked || next.decision_revision <= row.decision_revision {
                return Err(StaffError::Unavailable);
            }
            self.issue_staff_revocation(tx, context, (id, target), &next)
                .await?;
        }
        notify(tx, notifications, target, |locale| {
            let locale = crate::reports::web::Locale::from(locale);
            format!("{}: {}", locale.text(label), body)
        })
        .await?;
        Ok((
            row.audit(&workflow.0, workflow.1)?,
            next.audit(appeal_status, appeal_version)?,
        ))
    }

    async fn revoke_gm_appeal(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: CheckContext,
        id: Uuid,
        owner: Uuid,
    ) -> Result<(), StaffError> {
        // N009 is already locked by the appeal trigger. Preserve the shared
        // issuance order and serialize the Game state read with its receipts.
        enforcement::lock_publication(tx)
            .await
            .map_err(|_| StaffError::Unavailable)?;
        let before = StaffCharacterSanction::latest(tx, id, owner).await?;
        if !self.staff_enforcement.reader_enabled || !self.gm_profiles.enabled(before.profile()?) {
            return Err(StaffError::Unavailable);
        }
        let head: (Option<String>, Option<i64>) = sqlx::query_as(
            "SELECT convert_from(r.result,'UTF8')::jsonb->>'stream_state',
                    (convert_from(r.result,'UTF8')::jsonb->>'accepted_decision_revision')::bigint
             FROM support_enforcement_commands c
             LEFT JOIN support_enforcement_current_results r ON r.operation_id=c.operation_id AND r.terminal
             WHERE c.sanction_stream_id=$1 ORDER BY c.position DESC LIMIT 1",
        )
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|_| StaffError::Unavailable)?
        .ok_or(StaffError::Conflict)?;
        let prior = match (head.0.as_deref(), head.1) {
            (Some("ACTIVE"), Some(prior)) => Some(prior),
            (Some("REVOKED" | "EXPIRED" | "NONE"), _) => None,
            _ => return Err(StaffError::Conflict),
        };
        // The accepted appeal's trigger has already published the revoked
        // N009 revision. Use that exact revision for the Game command.
        if !before.revoked {
            return Err(StaffError::Unavailable);
        }
        if let Some(prior) = prior {
            self.publish_staff_revocation(tx, context, (id, owner), &before, prior, true)
                .await?;
        }
        Ok(())
    }

    async fn issue_staff_revocation(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: CheckContext,
        (id, account): (Uuid, Uuid),
        decision: &StaffCharacterSanction,
    ) -> Result<(), StaffError> {
        let profile = decision.profile()?;
        let settings = self.staff_enforcement;
        if !settings.reader_enabled || !settings.profiles.enabled(profile) {
            return Ok(());
        }
        // Display-only N009 revisions can advance independently of the Game
        // precondition. Use the last issued command and the new N009 revision.
        enforcement::lock_publication(tx)
            .await
            .map_err(|_| StaffError::Unavailable)?;
        let prior: Option<i64> = sqlx::query_scalar(
            "SELECT COALESCE((convert_from(r.result,'UTF8')::jsonb->>'accepted_decision_revision')::bigint,
                             c.decision_revision)
             FROM support_enforcement_commands c
             LEFT JOIN support_enforcement_current_results r ON r.operation_id=c.operation_id
                  AND r.terminal AND r.state='REJECTED'
             WHERE c.sanction_stream_id=$1 ORDER BY c.decision_revision DESC,c.position DESC LIMIT 1",
        )
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|_| StaffError::Unavailable)?;
        let Some(prior_revision) = prior else {
            return Ok(());
        };
        self.publish_staff_revocation(tx, context, (id, account), decision, prior_revision, false)
            .await
    }

    async fn publish_staff_revocation(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: CheckContext,
        (id, account): (Uuid, Uuid),
        decision: &StaffCharacterSanction,
        prior_revision: i64,
        typed: bool,
    ) -> Result<(), StaffError> {
        use enforcement::Intent;
        let profile = decision.profile()?;
        let settings = self.staff_enforcement;
        let profiles = if typed {
            self.gm_profiles
        } else {
            settings.profiles
        };
        if !settings.reader_enabled || !profiles.enabled(profile) {
            return Err(StaffError::Unavailable);
        }
        let policy_revision = self.staff_policy_revision.ok_or(StaffError::Unavailable)?;
        let operation_id = Uuid::now_v7();
        let correlation_id = Uuid::now_v7();
        let audit_ref = audit::append(
            tx,
            Entry {
                context: AuditContext { actor: Some(context.account), request_id: correlation_id },
                action: if typed {
                    "game.enforcement.appeal_revoke_requested"
                } else {
                    "support.enforcement_command_issued"
                },
                target: &id.to_string(),
                before: json!({"decision_revision": prior_revision}),
                after: json!({"decision_revision": decision.decision_revision, "profile": profile.as_str(), "intent": "REVOKE", "operation_id": operation_id}),
            },
        )
        .await
        .map_err(|_| StaffError::Unavailable)?;
        let decided_at_ms =
            sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint")
                .fetch_one(&mut **tx)
                .await
                .map_err(|_| StaffError::Unavailable)?;
        let command = enforcement::Command {
            operation_id,
            sanction_stream_id: id,
            intent: Intent::Revoke,
            profile,
            decision_revision: decision.decision_revision,
            prior_decision_revision: Some(prior_revision),
            policy_revision,
            account_id: account,
            character_id: decision.character_id,
            effective_at_ms: None,
            expires_at_ms: None,
            reason_code: Some(
                u16::try_from(decision.reason_code).map_err(|_| StaffError::Unavailable)?,
            ),
            decided_at_ms,
            audit_ref,
            correlation_id,
        };
        if typed {
            require_appeal_step_up(tx, context).await?;
            enforcement::persist_typed_decision(tx, &command)
                .await
                .map_err(|_| StaffError::Unavailable)?;
        }
        enforcement::record(tx, &profiles, &command)
            .await
            .map_err(|error| match error {
                enforcement::Error::Conflict | enforcement::Error::Stale => StaffError::Conflict,
                _ => StaffError::Unavailable,
            })?
            .ok_or(StaffError::Unavailable)?;
        if typed {
            require_appeal_step_up(tx, context).await?;
        }
        Ok(())
    }
}

async fn require_appeal_step_up(
    tx: &mut Transaction<'_, Postgres>,
    context: CheckContext,
) -> Result<(), StaffError> {
    if oteryn_admin::console::enforcement::appeal_step_up_current(tx, context)
        .await
        .map_err(|_| StaffError::Unavailable)?
    {
        Ok(())
    } else {
        Err(StaffError::Denied)
    }
}

#[derive(sqlx::FromRow)]
struct StaffSanction {
    status: String,
    lock_version: i64,
    category: String,
    effective_at_ms: i64,
    expires_at_ms: Option<i64>,
    created_by: Uuid,
    public_reason: String,
    enforcement_profile: Option<String>,
}

#[derive(sqlx::FromRow)]
struct StaffCharacterSanction {
    decision_revision: i64,
    kind: i16,
    character_id: Uuid,
    reason_code: i32,
    reason_text: String,
    starts_at_ms: i64,
    ends_at_ms: i64,
    revoked: bool,
}

impl StaffCharacterSanction {
    fn profile(&self) -> Result<enforcement::Profile, StaffError> {
        match self.kind {
            1 => Ok(enforcement::Profile::Mute),
            2 => Ok(enforcement::Profile::Jail),
            _ => Err(StaffError::Conflict),
        }
    }

    async fn latest(
        tx: &mut Transaction<'_, Postgres>,
        id: Uuid,
        owner: Uuid,
    ) -> Result<Self, StaffError> {
        sqlx::query_as(
            "SELECT decision_revision,kind,character_id,reason_code,reason_text,starts_at_ms,ends_at_ms,revoked
             FROM support_sanction_export_revisions WHERE sanction_stream_id=$1 AND account_id=$2 AND kind IN (1,2)
             ORDER BY decision_revision DESC LIMIT 1",
        )
        .bind(id)
        .bind(owner)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|_| StaffError::Unavailable)?
        .ok_or(StaffError::NotFound)
    }

    fn display_version(&self, appeal_version: i64) -> Result<i64, StaffError> {
        self.decision_revision
            .checked_add(appeal_version - 1)
            .ok_or(StaffError::Conflict)
    }

    fn audit(&self, appeal_status: &str, appeal_version: i64) -> Result<Value, StaffError> {
        Ok(json!({
            "status": if self.revoked { "revoked" } else { "active" },
            "lock_version": self.display_version(appeal_version)?,
            "sanction_version": self.decision_revision,
            "appeal_version": appeal_version,
            "appeal_status": appeal_status,
            "category": "restriction",
            "effective_at_ms": self.starts_at_ms,
            "expires_at_ms": self.ends_at_ms,
        }))
    }
}

async fn decide_staff_appeal(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    target: Uuid,
    workflow: &(String, i64),
    command: &Command,
) -> Result<appeals::History, StaffError> {
    command.transition(&workflow.0)?;
    let Command::Appeal {
        appeal_status,
        appeal_outcome,
    } = command
    else {
        return Err(StaffError::Invalid);
    };
    let status = match appeal_status.as_str() {
        "reviewing" => Status::Reviewing,
        "accepted" => Status::Accepted,
        "rejected" => Status::Rejected,
        _ => return Err(StaffError::Invalid),
    };
    appeals::Appeals { enabled: true }
        .change(
            tx,
            target,
            id,
            workflow.1,
            appeals::Action::Decide {
                status,
                outcome: appeal_outcome,
            },
        )
        .await
        .map_err(|error| match error {
            appeals::Error::Conflict => StaffError::Conflict,
            appeals::Error::Invalid => StaffError::Invalid,
            _ => StaffError::Unavailable,
        })
}

fn expiry_ms(expiry: Option<i64>) -> Result<Option<i64>, oteryn_admin::support::Error> {
    expiry
        .map(|time| {
            time.checked_mul(1000)
                .ok_or(oteryn_admin::support::Error::Invalid)
        })
        .transpose()
}

async fn register_appeal(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    owner: Uuid,
) -> Result<(), oteryn_admin::support::Error> {
    crate::appeals::Appeals { enabled: true }
        .register(tx, id, owner)
        .await
        .map_err(|_| oteryn_admin::support::Error::Unavailable)
}
