//! Authorized Platform decisions and their public and Game-facing lineage.
use super::super::{
    Error,
    enforcement::{self, Command, Intent, Profile, Profiles},
    valid_id,
};
use super::{Accounts, Service};
use crate::appeals::{Action, Appeals, Status};
use oteryn_admin::{
    audit::{self, AuditContext, Entry},
    rbac::{self, Authorizer, CheckContext, Permission},
};
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

#[derive(Debug, Clone, Copy)]
pub struct EnforcementTarget {
    pub account: Uuid,
    pub character: Uuid,
    pub profile: Profile,
}

/// Public terms and the moderation policy revision from the trusted caller.
#[derive(Debug, Clone, Copy)]
pub struct EnforcementTerms<'a> {
    pub effective_at_ms: i64,
    pub expires_at_ms: i64,
    pub reason_code: u16,
    pub public_reason: &'a str,
    pub policy_revision: i64,
}

#[derive(Debug, Clone, Copy)]
pub enum EnforcementAction<'a> {
    Apply {
        target: EnforcementTarget,
        terms: EnforcementTerms<'a>,
    },
    Replace {
        current: EnforcementVersion,
        terms: EnforcementTerms<'a>,
    },
    Revoke {
        current: EnforcementVersion,
    },
}

/// Match the current Platform decision before replacing or revoking it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnforcementVersion {
    pub sanction_stream_id: Uuid,
    pub revision: i64,
}

#[derive(sqlx::FromRow)]
struct Decision {
    id: Uuid,
    account_id: Uuid,
    character_id: Uuid,
    profile: String,
    revision: i64,
    command_revision: Option<i64>,
    local_only: bool,
    revoked: bool,
    effective_at_ms: i64,
    expires_at_ms: i64,
    policy_revision: i64,
    reason_code: i32,
    public_reason: String,
    moderator_notes: Option<String>,
}

impl Decision {
    async fn lock(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<Self, Error> {
        sqlx::query_as("SELECT * FROM support_enforcement_decisions WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(Error::NotFound)
    }

    fn audit(&self) -> Value {
        json!({
            "sanction_stream_id": self.id, "decision_revision": self.revision,
            "account_id": self.account_id, "character_id": self.character_id,
            "profile": self.profile, "policy_revision": self.policy_revision,
            "reason_code": self.reason_code, "effective_at_ms": self.effective_at_ms,
            "expires_at_ms": self.expires_at_ms, "revoked": self.revoked,
            "local_only": self.local_only
        })
    }

    async fn save(&self, tx: &mut Transaction<'_, Postgres>) -> Result<(), Error> {
        let changed = sqlx::query(
            "INSERT INTO support_enforcement_decisions
                (id,account_id,character_id,profile,revision,command_revision,local_only,revoked,
                 effective_at_ms,expires_at_ms,policy_revision,reason_code,public_reason,moderator_notes)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)
             ON CONFLICT (id) DO UPDATE SET
                 revision=EXCLUDED.revision,command_revision=EXCLUDED.command_revision,
                 local_only=EXCLUDED.local_only,revoked=EXCLUDED.revoked,
                 effective_at_ms=EXCLUDED.effective_at_ms,expires_at_ms=EXCLUDED.expires_at_ms,
                 policy_revision=EXCLUDED.policy_revision,reason_code=EXCLUDED.reason_code,
                 public_reason=EXCLUDED.public_reason,moderator_notes=EXCLUDED.moderator_notes
             WHERE support_enforcement_decisions.revision = EXCLUDED.revision - 1",
        )
        .bind(self.id)
        .bind(self.account_id)
        .bind(self.character_id)
        .bind(&self.profile)
        .bind(self.revision)
        .bind(self.command_revision)
        .bind(self.local_only)
        .bind(self.revoked)
        .bind(self.effective_at_ms)
        .bind(self.expires_at_ms)
        .bind(self.policy_revision)
        .bind(self.reason_code)
        .bind(&self.public_reason)
        .bind(&self.moderator_notes)
        .execute(&mut **tx)
        .await?;
        if changed.rows_affected() != 1 {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    async fn publish(&self, tx: &mut Transaction<'_, Postgres>, kind: i16) -> Result<(), Error> {
        // Serialize publication with all existing N009 writers. Local revisions
        // can leave gaps, so write the decision revision verbatim.
        let published = sqlx::query(
            "WITH next AS (
                 UPDATE support_sanction_export_counter SET position=position+1
                 WHERE singleton RETURNING position
             )
             INSERT INTO support_sanction_export_revisions
                (position,sanction_stream_id,decision_revision,account_id,character_id,kind,
                 reason_code,reason_text,starts_at_ms,ends_at_ms,revoked)
             SELECT position,$1,$2,$3,$4,$5,$6,$7,$8,$9,$10 FROM next",
        )
        .bind(self.id)
        .bind(self.revision)
        .bind(self.account_id)
        .bind(self.character_id)
        .bind(kind)
        .bind(self.reason_code)
        .bind(&self.public_reason)
        .bind(self.effective_at_ms)
        .bind(self.expires_at_ms)
        .bind(self.revoked)
        .execute(&mut **tx)
        .await?;
        if published.rows_affected() != 1 {
            return Err(Error::Unavailable);
        }
        Ok(())
    }
}

impl Service {
    pub fn with_enforcement_profiles(mut self, profiles: Profiles) -> Self {
        self.enforcement_profiles = profiles;
        self
    }

    /// Create or supersede a typed decision using trusted staff context and a
    /// stable request key. Authorization, persistence, audit and dispatch commit together.
    pub async fn decide_enforcement(
        &self,
        context: CheckContext,
        request: Uuid,
        action: EnforcementAction<'_>,
    ) -> Result<EnforcementVersion, Error> {
        self.staff_preflight(context, request).await?;
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        let id = match action {
            EnforcementAction::Apply { .. } => Uuid::now_v7(),
            EnforcementAction::Replace { current, .. } | EnforcementAction::Revoke { current } => {
                current.sanction_stream_id
            }
        };
        let (_, state) = self
            .decide_enforcement_in(
                &mut tx,
                AuditContext {
                    actor: Some(context.account),
                    request_id: request,
                },
                context,
                id,
                action,
                None,
            )
            .await?;
        self.staff(&mut tx, context, request).await?;
        tx.commit().await?;
        Ok(EnforcementVersion {
            sanction_stream_id: id,
            revision: state.revision,
        })
    }

    async fn decide_enforcement_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        audit_context: AuditContext,
        context: CheckContext,
        id: Uuid,
        action: EnforcementAction<'_>,
        notes: Option<&str>,
    ) -> Result<(Value, Decision), Error> {
        let request = audit_context.request_id;
        let (owner, intent, terms) = match action {
            EnforcementAction::Apply { target, terms } => {
                valid_id(id)?;
                valid_id(target.account)?;
                valid_id(target.character)?;
                (target.account, Intent::Apply, Some(terms))
            }
            EnforcementAction::Replace { current, terms } => (
                enforcement_owner(tx, current.sanction_stream_id)
                    .await?
                    .ok_or(Error::NotFound)?,
                Intent::Replace,
                Some(terms),
            ),
            EnforcementAction::Revoke { current } => (
                enforcement_owner(tx, current.sanction_stream_id)
                    .await?
                    .ok_or(Error::NotFound)?,
                Intent::Revoke,
                None,
            ),
        };
        self.authorize_enforcement(tx, context, request, owner)
            .await?;
        let (mut state, before) = match action {
            EnforcementAction::Apply { target, terms } => (
                Decision {
                    id,
                    account_id: owner,
                    character_id: target.character,
                    profile: target.profile.as_str().to_owned(),
                    revision: 0,
                    command_revision: None,
                    local_only: true,
                    revoked: false,
                    effective_at_ms: terms.effective_at_ms,
                    expires_at_ms: terms.expires_at_ms,
                    policy_revision: terms.policy_revision,
                    reason_code: i32::from(terms.reason_code),
                    public_reason: terms.public_reason.trim().to_owned(),
                    moderator_notes: None,
                },
                Value::Null,
            ),
            EnforcementAction::Replace { current, .. } | EnforcementAction::Revoke { current } => {
                let state = Decision::lock(tx, id).await?;
                if state.revision != current.revision || state.revoked {
                    return Err(Error::Conflict);
                }
                let before = state.audit();
                (state, before)
            }
        };
        if intent == Intent::Apply
            && sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM support_staff_sanction_queue WHERE id=$1)
                     OR EXISTS(SELECT 1 FROM audit_log
                               WHERE request_id=$2 AND action='support.typed_enforcement_decided')",
            )
            .bind(id)
            .bind(request)
            .fetch_one(&mut **tx)
            .await?
        {
            return Err(Error::Conflict);
        }
        let decided_at_ms = decision_time(tx).await?;
        if let Some(terms) = terms {
            let reason = terms.public_reason.trim();
            if reason.is_empty()
                || reason.len() > 120
                || reason.chars().any(char::is_control)
                || terms.effective_at_ms <= 0
                || terms.expires_at_ms <= terms.effective_at_ms
                || terms.expires_at_ms <= decided_at_ms
                || terms.expires_at_ms > 253_402_300_799_000
                || terms.policy_revision <= 0
                || terms.reason_code == 0
            {
                return Err(Error::InvalidInput);
            }
            require_character(tx, owner, state.character_id).await?;
            state.effective_at_ms = terms.effective_at_ms;
            state.expires_at_ms = terms.expires_at_ms;
            state.policy_revision = terms.policy_revision;
            state.reason_code = i32::from(terms.reason_code);
            state.public_reason = reason.to_owned();
        }
        if let Some(notes) = notes {
            let notes = notes.trim();
            state.moderator_notes = (!notes.is_empty()).then(|| notes.to_owned());
        }
        state.revoked = intent == Intent::Revoke;
        self.record_enforcement(
            tx,
            &mut state,
            audit_context,
            before.clone(),
            Some(intent),
            decided_at_ms,
        )
        .await?;
        if intent == Intent::Apply {
            sqlx::query("INSERT INTO support_appeal_workflows (sanction_id,owner_id,typed_enforcement) VALUES ($1,$2,true)")
                .bind(id).bind(owner).execute(&mut **tx).await?;
        }
        Ok((before, state))
    }

    pub(crate) async fn staff_character_decision(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: CheckContext,
        (id, version): (Uuid, i64),
        form: &oteryn_admin::support::Command,
    ) -> Result<(Uuid, Value, Value), Error> {
        use oteryn_admin::support::{Command, EnforcementProfile, GameSanctionProfile};
        form.validate().map_err(|_| Error::InvalidInput)?;
        let (target, terms, notes, create, revoke, request_id) = match form {
            Command::CharacterSanction {
                create,
                status,
                target,
                character_id,
                profile,
                effective_at,
                expires_at,
                public_reason,
                moderator_notes,
            } => {
                let profile = match profile {
                    EnforcementProfile::Mute => Profile::Mute,
                    EnforcementProfile::Jail => Profile::Jail,
                };
                (
                    EnforcementTarget {
                        account: *target,
                        character: *character_id,
                        profile,
                    },
                    browser_terms(*effective_at, *expires_at, 1, public_reason)?,
                    moderator_notes,
                    *create,
                    status == "revoked",
                    if *create { id } else { Uuid::now_v7() },
                )
            }
            Command::IssueGameSanction(sanction) => {
                let profile = match sanction.profile {
                    GameSanctionProfile::Mute => Profile::Mute,
                    GameSanctionProfile::Jail => Profile::Jail,
                };
                if !self.enforcement_profiles.enabled(profile) {
                    return Err(Error::Disabled);
                }
                (
                    EnforcementTarget {
                        account: sanction.target,
                        character: sanction.character,
                        profile,
                    },
                    browser_terms(
                        sanction.effective_at,
                        sanction.expires_at,
                        sanction.reason_code.get(),
                        &sanction.public_reason,
                    )?,
                    &sanction.moderator_notes,
                    true,
                    false,
                    id,
                )
            }
            _ => return Err(Error::InvalidInput),
        };
        // For either create form, the submitted UUID is a request key.
        let id = if create { Uuid::now_v7() } else { id };
        let action = if create {
            form.transition("absent").map_err(|_| Error::InvalidInput)?;
            EnforcementAction::Apply { target, terms }
        } else {
            let state = Decision::lock(tx, id).await?;
            if state.account_id != target.account
                || state.character_id != target.character
                || state.profile != target.profile.as_str()
            {
                return Err(Error::InvalidInput);
            }
            let workflow: i64 = sqlx::query_scalar(
                "SELECT version FROM support_appeal_workflows
                 WHERE sanction_id=$1 AND owner_id=$2 AND typed_enforcement FOR UPDATE",
            )
            .bind(id)
            .bind(state.account_id)
            .fetch_one(&mut **tx)
            .await?;
            if staff_version(state.revision, workflow)? != version || state.revoked {
                return Err(Error::Conflict);
            }
            let current = EnforcementVersion {
                sanction_stream_id: id,
                revision: state.revision,
            };
            if revoke {
                EnforcementAction::Revoke { current }
            } else {
                if state.expires_at_ms <= decision_time(tx).await? {
                    return Err(Error::Conflict);
                }
                let terms = EnforcementTerms {
                    reason_code: u16::try_from(state.reason_code)
                        .map_err(|_| Error::Unavailable)?,
                    policy_revision: state.policy_revision,
                    effective_at_ms: preserve_milliseconds(
                        terms.effective_at_ms,
                        state.effective_at_ms,
                    ),
                    expires_at_ms: preserve_milliseconds(terms.expires_at_ms, state.expires_at_ms),
                    ..terms
                };
                EnforcementAction::Replace { current, terms }
            }
        };
        let (before, state) = self
            .decide_enforcement_in(
                tx,
                AuditContext {
                    actor: Some(context.account),
                    request_id,
                },
                context,
                id,
                action,
                Some(notes),
            )
            .await?;
        Ok((id, before, state.audit()))
    }

    async fn authorize_enforcement(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: CheckContext,
        request: Uuid,
        owner: Uuid,
    ) -> Result<(), Error> {
        self.staff_input(context, request)?;
        let auth = Authorizer::new(self.pool.clone(), Accounts(self.pool.clone()));
        rbac::authorize_mutation(
            tx,
            &[owner],
            &auth,
            context,
            &[Permission::Access, Permission::ManageSupportEnforcement],
        )
        .await?;
        require_target_account(tx, owner).await
    }

    async fn record_enforcement(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        state: &mut Decision,
        audit_context: AuditContext,
        before: Value,
        intent: Option<Intent>,
        decided_at_ms: i64,
    ) -> Result<(), Error> {
        state.revision = state
            .revision
            .checked_add(1)
            .ok_or(Error::RevisionExhausted)?;
        let (profile, kind) = match state.profile.as_str() {
            "MUTE" => (Profile::Mute, 1),
            "JAIL" => (Profile::Jail, 2),
            _ => return Err(Error::Unavailable),
        };
        let enabled = self.enforcement_profiles.enabled(profile);
        let prior = state.command_revision;
        if intent.is_some() && prior.is_some() && !enabled {
            return Err(Error::Disabled);
        }
        let dispatch =
            intent.filter(|intent| enabled && (*intent == Intent::Apply || prior.is_some()));
        if intent.is_some() {
            state.local_only = dispatch.is_none();
        }
        if dispatch.is_some() {
            state.command_revision = Some(state.revision);
        }
        state.save(tx).await?;
        let audit_ref = audit::append(
            tx,
            Entry {
                context: audit_context,
                action: "support.typed_enforcement_decided",
                target: &state.id.to_string(),
                before,
                after: state.audit(),
            },
        )
        .await
        .map_err(|error| match error {
            rbac::Error::Storage(sqlx::Error::Database(ref db))
                if db.constraint() == Some("support_enforcement_decision_request") =>
            {
                Error::Conflict
            }
            other => Error::Authorization(other),
        })?;
        if enabled && !state.local_only {
            state.publish(tx, kind).await?;
        }
        if let Some(intent) = dispatch {
            let timed = matches!(intent, Intent::Apply | Intent::Replace);
            let command = Command {
                operation_id: Uuid::now_v7(),
                sanction_stream_id: state.id,
                intent,
                profile,
                decision_revision: state.revision,
                prior_decision_revision: prior,
                policy_revision: state.policy_revision,
                account_id: state.account_id,
                character_id: state.character_id,
                effective_at_ms: timed.then_some(state.effective_at_ms),
                expires_at_ms: timed.then_some(state.expires_at_ms),
                reason_code: Some(
                    u16::try_from(state.reason_code).map_err(|_| Error::Unavailable)?,
                ),
                decided_at_ms,
                audit_ref,
                correlation_id: audit_context.request_id,
            };
            enforcement::record(tx, &self.enforcement_profiles, &command)
                .await
                .map_err(|error| match error {
                    enforcement::Error::Storage(error) => Error::Storage(error),
                    enforcement::Error::Conflict | enforcement::Error::Stale => Error::Conflict,
                    _ => Error::Unavailable,
                })?
                .ok_or(Error::Unavailable)?;
        }
        Ok(())
    }

    // The caller supplies the authenticated owner, just as the legacy appeal
    // adapter does. The stream and displayed version alone confer no authority.
    pub async fn submit_enforcement_appeal(
        &self,
        owner: Uuid,
        id: Uuid,
        version: i64,
        message: &str,
    ) -> Result<(), Error> {
        if !self.features.sanctions {
            return Err(Error::Disabled);
        }
        valid_id(owner)?;
        valid_id(id)?;
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        require_target_account(&mut tx, owner).await?;
        let state = Decision::lock(&mut tx, id).await?;
        if state.account_id != owner {
            return Err(Error::NotFound);
        }
        change_appeal(&mut tx, &state, version, Action::Submit(message)).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn staff_apply_enforcement_appeal(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: CheckContext,
        binding: (Uuid, i64),
        appeal_status: &str,
        outcome: &str,
    ) -> Result<Option<(Uuid, Value, Value)>, Error> {
        let (id, version) = binding;
        let Some(owner) = enforcement_owner(tx, id).await? else {
            return Ok(None);
        };
        let status = match appeal_status {
            "reviewing" => Status::Reviewing,
            "accepted" => Status::Accepted,
            "rejected" => Status::Rejected,
            _ => return Err(Error::InvalidInput),
        };
        let request_id = Uuid::now_v7();
        self.authorize_enforcement(tx, context, request_id, owner)
            .await?;
        let mut state = Decision::lock(tx, id).await?;
        let appeal = change_appeal(tx, &state, version, Action::Decide { status, outcome }).await?;
        let before = state.audit();
        let revoke = status == Status::Accepted && !state.revoked;
        if revoke {
            state.revoked = true;
        }
        let decided_at_ms = decision_time(tx).await?;
        self.record_enforcement(
            tx,
            &mut state,
            AuditContext {
                actor: Some(context.account),
                request_id,
            },
            before.clone(),
            revoke.then_some(Intent::Revoke),
            decided_at_ms,
        )
        .await?;
        let version = staff_version(state.revision, appeal.version)?;
        let after = json!({
            "decision": state.audit(), "appeal_status": appeal_status, "lock_version": version
        });
        Ok(Some((owner, before, after)))
    }
}

pub(super) async fn enforcement_owner(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<Option<Uuid>, Error> {
    valid_id(id)?;
    Ok(
        sqlx::query_scalar("SELECT account_id FROM support_enforcement_decisions WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?,
    )
}

async fn require_target_account(
    tx: &mut Transaction<'_, Postgres>,
    owner: Uuid,
) -> Result<(), Error> {
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(owner)
            .fetch_optional(&mut **tx)
            .await?;
    if matches!(status.as_deref(), Some("active" | "suspended")) {
        Ok(())
    } else {
        Err(Error::Denied)
    }
}

async fn decision_time(tx: &mut Transaction<'_, Postgres>) -> Result<i64, Error> {
    Ok(
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp())*1000)::bigint")
            .fetch_one(&mut **tx)
            .await?,
    )
}

async fn require_character(
    tx: &mut Transaction<'_, Postgres>,
    owner: Uuid,
    character: Uuid,
) -> Result<(), Error> {
    // The LCFA publisher locks this singleton before changing snapshots or
    // character rows. Use the same freshness bounds as native ticket issuance.
    let source: Option<(String, String)> = sqlx::query_as(
        "SELECT highest_epoch, source_authority FROM account_character_feed
         WHERE id=1 AND highest_epoch=watermark_epoch
           AND complete_through<=extract(epoch FROM clock_timestamp())+1
           AND extract(epoch FROM clock_timestamp())-complete_through+1<=30
         FOR SHARE",
    )
    .fetch_optional(&mut **tx)
    .await?;
    let (epoch, authority) = source.ok_or(Error::Unavailable)?;
    let listed: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM account_characters c JOIN account_character_snapshots s USING(account_id)
            WHERE c.account_id=$1 AND c.character_id=$2 AND NOT s.invalid
              AND s.projection_epoch=$3 AND s.source_authority=$4
         )",
    )
    .bind(owner)
    .bind(character)
    .bind(epoch)
    .bind(authority)
    .fetch_one(&mut **tx)
    .await?;
    if listed { Ok(()) } else { Err(Error::Denied) }
}

// Browser forms use Unix seconds. Keep subsecond precision on unchanged terms.
fn preserve_milliseconds(submitted: i64, current: i64) -> i64 {
    if submitted / 1000 == current / 1000 {
        current
    } else {
        submitted
    }
}

fn browser_terms(
    effective_at: i64,
    expires_at: i64,
    reason_code: u16,
    public_reason: &str,
) -> Result<EnforcementTerms<'_>, Error> {
    Ok(EnforcementTerms {
        effective_at_ms: effective_at.checked_mul(1000).ok_or(Error::InvalidInput)?,
        expires_at_ms: expires_at.checked_mul(1000).ok_or(Error::InvalidInput)?,
        reason_code,
        public_reason,
        policy_revision: 1,
    })
}

fn staff_version(revision: i64, workflow: i64) -> Result<i64, Error> {
    revision
        .checked_add(workflow - 1)
        .ok_or(Error::RevisionExhausted)
}

async fn change_appeal(
    tx: &mut Transaction<'_, Postgres>,
    state: &Decision,
    version: i64,
    action: Action<'_>,
) -> Result<crate::appeals::History, Error> {
    let workflow: i64 = sqlx::query_scalar(
        "SELECT version FROM support_appeal_workflows
         WHERE sanction_id=$1 AND owner_id=$2 AND typed_enforcement FOR UPDATE",
    )
    .bind(state.id)
    .bind(state.account_id)
    .fetch_one(&mut **tx)
    .await?;
    if version != staff_version(state.revision, workflow)? {
        return Err(Error::Conflict);
    }
    Appeals { enabled: true }
        .change(tx, state.account_id, state.id, workflow, action)
        .await
        .map_err(|error| match error {
            crate::appeals::Error::Conflict => Error::Conflict,
            crate::appeals::Error::Invalid => Error::InvalidInput,
            crate::appeals::Error::Database(error) => Error::Storage(error),
            _ => Error::Unavailable,
        })
}
