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
    console::enforcement::{
        Action as ConsoleAction, Decision as ConsoleDecision, Target as ConsoleTarget,
    },
    rbac::{self, Authorizer, CheckContext, Permission},
    support::GameSanction,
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

struct Publication {
    profiles: Profiles,
    intent: Option<Intent>,
    operation_id: Uuid,
    prior_revision: Option<i64>,
    resolve_staff_revision: bool,
}

impl Publication {
    fn staff(profiles: Profiles, intent: Option<Intent>, state: &Decision) -> Self {
        Self {
            profiles,
            intent,
            operation_id: Uuid::now_v7(),
            prior_revision: state.command_revision,
            resolve_staff_revision: true,
        }
    }

    fn dispatch(&self, enabled: bool) -> Result<Option<Intent>, Error> {
        if self.intent.is_some() && self.prior_revision.is_some() && !enabled {
            return Err(Error::Unavailable);
        }
        Ok(self.intent.filter(|intent| {
            enabled && (*intent == Intent::Apply || self.prior_revision.is_some())
        }))
    }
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

    fn set_terms(&mut self, terms: EnforcementTerms<'_>, decided_at_ms: i64) -> Result<(), Error> {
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
        self.effective_at_ms = terms.effective_at_ms;
        self.expires_at_ms = terms.expires_at_ms;
        self.policy_revision = terms.policy_revision;
        self.reason_code = i32::from(terms.reason_code);
        self.public_reason = reason.to_owned();
        Ok(())
    }

    async fn save(&self, tx: &mut Transaction<'_, Postgres>) -> Result<(), Error> {
        let changed = sqlx::query(
            "INSERT INTO support_enforcement_decisions
                (id,account_id,character_id,profile,revision,command_revision,local_only,revoked,
                 effective_at_ms,expires_at_ms,policy_revision,reason_code,public_reason)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)
             ON CONFLICT (id) DO UPDATE SET
                 revision=EXCLUDED.revision,command_revision=EXCLUDED.command_revision,
                 local_only=EXCLUDED.local_only,revoked=EXCLUDED.revoked,
                 effective_at_ms=EXCLUDED.effective_at_ms,expires_at_ms=EXCLUDED.expires_at_ms,
                 policy_revision=EXCLUDED.policy_revision,reason_code=EXCLUDED.reason_code,
                 public_reason=EXCLUDED.public_reason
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
        let version = self
            .decide_enforcement_in(&mut tx, context, request, action)
            .await?;
        tx.commit().await?;
        Ok(version)
    }

    async fn decide_enforcement_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: CheckContext,
        request: Uuid,
        action: EnforcementAction<'_>,
    ) -> Result<EnforcementVersion, Error> {
        let (id, owner, intent, terms) = match action {
            EnforcementAction::Apply { target, terms } => {
                valid_id(target.account)?;
                valid_id(target.character)?;
                (Uuid::now_v7(), target.account, Intent::Apply, Some(terms))
            }
            EnforcementAction::Replace { current, terms } => (
                current.sanction_stream_id,
                enforcement_owner(tx, current.sanction_stream_id)
                    .await?
                    .ok_or(Error::NotFound)?,
                Intent::Replace,
                Some(terms),
            ),
            EnforcementAction::Revoke { current } => (
                current.sanction_stream_id,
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
        let decided_at_ms = decision_time(tx).await?;
        if let Some(terms) = terms {
            state.set_terms(terms, decided_at_ms)?;
            require_character(tx, owner, state.character_id).await?;
        }
        state.revoked = intent == Intent::Revoke;
        let publication = Publication::staff(self.enforcement_profiles, Some(intent), &state);
        Self::record_enforcement(
            tx,
            &mut state,
            AuditContext {
                actor: Some(context.account),
                request_id: request,
            },
            before,
            publication,
            decided_at_ms,
        )
        .await?;
        if intent == Intent::Apply {
            sqlx::query("INSERT INTO support_appeal_workflows (sanction_id,owner_id,typed_enforcement) VALUES ($1,$2,true)")
                .bind(id).bind(owner).execute(&mut **tx).await?;
        }
        self.staff(tx, context, request).await?;
        Ok(EnforcementVersion {
            sanction_stream_id: id,
            revision: state.revision,
        })
    }

    pub(crate) async fn staff_update_typed(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: CheckContext,
        (id, version): (Uuid, i64),
        workflow_version: i64,
        command: &oteryn_admin::support::Command,
    ) -> Result<(Value, Value), Error> {
        let mut state = Decision::lock(tx, id).await?;
        let oteryn_admin::support::Command::CharacterSanction {
            create: false,
            status,
            target,
            character_id,
            profile,
            public_reason,
            moderator_notes,
            effective_at,
            expires_at,
            ..
        } = command
        else {
            return Err(Error::InvalidInput);
        };
        if *target != state.account_id
            || *character_id != state.character_id
            || profile.as_str() != state.profile
        {
            return Err(Error::InvalidInput);
        }
        let decided_at_ms = decision_time(tx).await?;
        if state.revoked
            || state.expires_at_ms <= decided_at_ms
            || staff_version(state.revision, workflow_version)? != version
        {
            return Err(Error::Conflict);
        }

        let before = state.audit();
        let intent = match status.as_str() {
            "active" => {
                let time = |input: i64, current: i64| -> Result<i64, Error> {
                    if input == current / 1000 {
                        Ok(current)
                    } else {
                        input.checked_mul(1000).ok_or(Error::InvalidInput)
                    }
                };
                let terms = EnforcementTerms {
                    effective_at_ms: time(*effective_at, state.effective_at_ms)?,
                    expires_at_ms: time(*expires_at, state.expires_at_ms)?,
                    reason_code: u16::try_from(state.reason_code)
                        .map_err(|_| Error::Unavailable)?,
                    public_reason,
                    policy_revision: state.policy_revision,
                };
                state.set_terms(terms, decided_at_ms)?;
                require_character(tx, state.account_id, state.character_id).await?;
                Intent::Replace
            }
            "revoked" => {
                if public_reason.trim() != state.public_reason
                    || *effective_at != state.effective_at_ms / 1000
                    || *expires_at != state.expires_at_ms / 1000
                {
                    return Err(Error::InvalidInput);
                }
                state.revoked = true;
                Intent::Revoke
            }
            _ => return Err(Error::InvalidInput),
        };
        let publication = Publication::staff(self.enforcement_profiles, Some(intent), &state);
        Self::record_enforcement(
            tx,
            &mut state,
            AuditContext {
                actor: Some(context.account),
                request_id: Uuid::now_v7(),
            },
            before.clone(),
            publication,
            decided_at_ms,
        )
        .await?;
        if intent == Intent::Replace {
            write_staff_notes(tx, id, moderator_notes).await?;
        }
        Ok((before, state.audit()))
    }

    /// Called under the admin mutation fence, which serializes against other
    /// issuers. Compare the submitted form with the original Apply, even if a
    /// later decision has superseded it. Private notes are set only at creation.
    pub(crate) async fn replay_staff_issuance(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: CheckContext,
        request: Uuid,
        sanction: &GameSanction,
    ) -> Result<bool, Error> {
        let matches: Option<bool> = sqlx::query_scalar(
            "SELECT a.actor IS NOT DISTINCT FROM $2
                 AND c.account_id=$3 AND c.character_id=$4 AND c.profile=$5
                 AND e.reason_code=$6 AND e.reason_text=$7
                 AND e.starts_at_ms=$8 AND e.ends_at_ms=$9
                 AND coalesce(d.moderator_notes,'')=$10
             FROM audit_log a
             JOIN support_enforcement_commands c
               ON c.sanction_stream_id=(a.after->>'sanction_stream_id')::uuid
               AND c.decision_revision=1 AND c.intent='APPLY'
               AND (convert_from(c.command,'UTF8')::jsonb->>'audit_ref')::uuid=a.id
             JOIN support_sanction_export_revisions e
               ON e.sanction_stream_id=c.sanction_stream_id AND e.decision_revision=1
             JOIN support_enforcement_decisions d ON d.id=c.sanction_stream_id
             WHERE a.request_id=$1 AND a.action='support.typed_enforcement_decided'",
        )
        .bind(request)
        .bind(context.account)
        .bind(sanction.target)
        .bind(sanction.character)
        .bind(sanction.profile.as_str())
        .bind(i32::from(sanction.reason_code.get()))
        .bind(sanction.public_reason.trim())
        .bind(
            sanction
                .effective_at
                .checked_mul(1000)
                .ok_or(Error::InvalidInput)?,
        )
        .bind(
            sanction
                .expires_at
                .checked_mul(1000)
                .ok_or(Error::InvalidInput)?,
        )
        .bind(sanction.moderator_notes.trim())
        .fetch_optional(&mut **tx)
        .await?;
        match matches {
            None => Ok(false),
            Some(false) => Err(Error::Conflict),
            Some(true) => {
                // The original issuance verified character ownership before committing.
                // A replay acknowledges that commit under current authorization.
                self.authorize_enforcement(tx, context, request, sanction.target)
                    .await?;
                self.staff(tx, context, request).await?;
                Ok(true)
            }
        }
    }

    pub(crate) async fn issue_staff_character(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: CheckContext,
        request: Uuid,
        sanction: &oteryn_admin::support::GameSanction,
        policy_revision: i64,
        require_game: bool,
    ) -> Result<bool, Error> {
        use oteryn_admin::support::GameSanctionProfile;
        use sha2::{Digest, Sha256};

        let profile = match sanction.profile {
            GameSanctionProfile::Mute => Profile::Mute,
            GameSanctionProfile::Jail => Profile::Jail,
        };
        if require_game && !self.enforcement_profiles.enabled(profile) {
            return Err(Error::Disabled);
        }
        let target = EnforcementTarget {
            account: sanction.target,
            character: sanction.character,
            profile,
        };
        let terms = EnforcementTerms {
            effective_at_ms: sanction
                .effective_at
                .checked_mul(1000)
                .ok_or(Error::InvalidInput)?,
            expires_at_ms: sanction
                .expires_at
                .checked_mul(1000)
                .ok_or(Error::InvalidInput)?,
            reason_code: sanction.reason_code.get(),
            public_reason: sanction.public_reason.trim(),
            policy_revision,
        };
        let fingerprint = json!([
            context.account,
            target.account,
            target.character,
            profile.as_str(),
            require_game,
            terms.effective_at_ms,
            terms.expires_at_ms,
            terms.reason_code,
            terms.public_reason,
            sanction.moderator_notes.trim()
        ]);
        let digest = Sha256::digest(fingerprint.to_string().as_bytes());
        let previous: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT payload_digest FROM support_staff_enforcement_requests WHERE request_id=$1",
        )
        .bind(request)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some(previous) = previous {
            // The committed request verified character ownership; a replay only
            // acknowledges it under current authorization.
            self.authorize_enforcement(tx, context, request, sanction.target)
                .await?;
            self.staff(tx, context, request).await?;
            return if previous.as_slice() == &digest[..] {
                Ok(false)
            } else {
                Err(Error::Conflict)
            };
        }
        if require_game
            && self
                .replay_staff_issuance(tx, context, request, sanction)
                .await?
        {
            return Ok(false);
        }
        let version = self
            .decide_enforcement_in(
                tx,
                context,
                request,
                EnforcementAction::Apply { target, terms },
            )
            .await?;
        write_staff_notes(tx, version.sanction_stream_id, &sanction.moderator_notes).await?;
        sqlx::query(
            "INSERT INTO support_staff_enforcement_requests (request_id, payload_digest)
             VALUES ($1,$2)",
        )
        .bind(request)
        .bind(&digest[..])
        .execute(&mut **tx)
        .await?;
        Ok(true)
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

    /// The console has authorized its mutation, proved ownership and locked
    /// publication in this transaction. Keep the correction in that same transaction.
    pub(in crate::sanctions) async fn correct_from_console(
        tx: &mut Transaction<'_, Postgres>,
        profiles: Profiles,
        target: &ConsoleTarget,
        input: &ConsoleDecision,
        current: EnforcementVersion,
        game_revision: i64,
    ) -> Result<(i64, Option<i64>), Error> {
        let mut state = Decision::lock(tx, current.sanction_stream_id).await?;
        let profile = input.profile.into();
        if !profiles.enabled(profile) {
            return Err(Error::Disabled);
        }
        if state.revision != current.revision
            || state.account_id != target.account
            || state.character_id != target.character
            || state.profile != profile.as_str()
            || state.command_revision.is_none()
            || (state.revoked && input.action != ConsoleAction::Revoke)
        {
            return Err(Error::Conflict);
        }

        let before = state.audit();
        let decided_at_ms = decision_time(tx).await?;
        let code = input.reason.code();
        let locale: String = sqlx::query_scalar("SELECT locale FROM accounts WHERE id=$1")
            .bind(target.account)
            .fetch_one(&mut **tx)
            .await?;
        let reason = enforcement::public_reason(code, &locale);
        let intent = match (input.action, input.minutes) {
            (ConsoleAction::Replace, Some(minutes)) => {
                state.set_terms(
                    EnforcementTerms {
                        effective_at_ms: decided_at_ms,
                        expires_at_ms: decided_at_ms + i64::from(minutes) * 60_000,
                        reason_code: code,
                        public_reason: reason,
                        policy_revision: state.policy_revision,
                    },
                    decided_at_ms,
                )?;
                Intent::Replace
            }
            (ConsoleAction::Revoke, None) => {
                state.revoked = true;
                state.reason_code = i32::from(code);
                state.public_reason = reason.to_owned();
                Intent::Revoke
            }
            _ => return Err(Error::InvalidInput),
        };
        Self::record_enforcement(
            tx,
            &mut state,
            AuditContext {
                actor: Some(input.actor),
                request_id: input.operation,
            },
            before,
            Publication {
                profiles,
                intent: Some(intent),
                operation_id: input.operation,
                // A rejected command can leave Game at an earlier revision.
                prior_revision: Some(game_revision),
                resolve_staff_revision: false,
            },
            decided_at_ms,
        )
        .await?;
        Ok((
            state.revision,
            (intent == Intent::Replace).then_some(state.expires_at_ms),
        ))
    }

    async fn record_enforcement(
        tx: &mut Transaction<'_, Postgres>,
        state: &mut Decision,
        audit_context: AuditContext,
        before: Value,
        publication: Publication,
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
        let enabled = publication.profiles.enabled(profile);
        let prior = publication.prior_revision;
        let dispatch = publication.dispatch(enabled)?;
        if publication.intent.is_some() {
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
            let prior = if publication.resolve_staff_revision && prior.is_some() {
                Some(
                    enforcement::staff_correction_revision(tx, state.id)
                        .await?
                        .filter(|revision| *revision > 0)
                        .ok_or(Error::Conflict)?,
                )
            } else {
                prior
            };
            let timed = matches!(intent, Intent::Apply | Intent::Replace);
            let command = Command {
                operation_id: publication.operation_id,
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
            enforcement::record(tx, &publication.profiles, &command)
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

    pub(super) async fn staff_revoke_typed(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: CheckContext,
        (id, version): (Uuid, i64),
        workflow_version: i64,
    ) -> Result<(Value, Value, String), Error> {
        let mut state = Decision::lock(tx, id).await?;
        if state.revoked || staff_version(state.revision, workflow_version)? != version {
            return Err(Error::Conflict);
        }
        let before = state.audit();
        state.revoked = true;
        let decided_at_ms = decision_time(tx).await?;
        let publication =
            Publication::staff(self.enforcement_profiles, Some(Intent::Revoke), &state);
        Self::record_enforcement(
            tx,
            &mut state,
            AuditContext {
                actor: Some(context.account),
                request_id: Uuid::now_v7(),
            },
            before.clone(),
            publication,
            decided_at_ms,
        )
        .await?;
        let after = json!({
            "decision": state.audit(), "lock_version": staff_version(state.revision, workflow_version)?
        });
        Ok((before, after, state.public_reason))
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
        let profiles = self.enforcement_profiles;
        let confirmed_active = if status == Status::Accepted
            && state.command_revision.is_some()
            && Profile::parse(&state.profile).is_some_and(|profile| profiles.enabled(profile))
        {
            enforcement::refused_correction_active_revision(tx, id).await?
        } else {
            None
        };
        // A refused revoke can leave Game active after the Platform has marked it revoked.
        let revoke = status == Status::Accepted && (!state.revoked || confirmed_active.is_some());
        if revoke {
            state.revoked = true;
        }
        let decided_at_ms = decision_time(tx).await?;
        let mut publication =
            Publication::staff(profiles, revoke.then_some(Intent::Revoke), &state);
        publication.prior_revision = confirmed_active.or(publication.prior_revision);
        Self::record_enforcement(
            tx,
            &mut state,
            AuditContext {
                actor: Some(context.account),
                request_id,
            },
            before.clone(),
            publication,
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

async fn write_staff_notes(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    notes: &str,
) -> Result<(), Error> {
    sqlx::query(
        "UPDATE support_enforcement_decisions SET moderator_notes=nullif($2,'') WHERE id=$1",
    )
    .bind(id)
    .bind(notes.trim())
    .execute(&mut **tx)
    .await?;
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_correction_dispatch_requires_enabled_profile_after_publication() {
        for intent in [Intent::Replace, Intent::Revoke] {
            let mut publication = Publication {
                profiles: Profiles::default(),
                intent: Some(intent),
                operation_id: Uuid::now_v7(),
                prior_revision: Some(1),
                resolve_staff_revision: true,
            };
            assert!(matches!(
                publication.dispatch(false),
                Err(Error::Unavailable)
            ));
            assert!(matches!(publication.dispatch(true), Ok(Some(result)) if result == intent));
            publication.prior_revision = None;
            assert!(matches!(publication.dispatch(false), Ok(None)));
            assert!(matches!(publication.dispatch(true), Ok(None)));
        }
    }
}
