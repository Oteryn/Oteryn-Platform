//! Browser dispatch of the accepted `staff.*` v1 profiles.
//!
//! Only CHARACTER scope is dispatched here: Platform sanctions and the
//! enforcement stream own ACCOUNT scope (GPO-15). The server supplies the
//! account, sanction identity, revision and expiry; the browser never does.
use super::*;

const ADMITTED: &str = "console.command.staff_admitted";
const NUMBERED: &str = "console.command.staff_numbered";
const DISPATCHED: &str = "console.command.staff_dispatched";
const REFUSED: &str = "console.command.staff_refused";
/// Accepted profile limits: 10 a minute for one actor, 100 for the environment.
const ACTOR_LIMIT: i64 = 10;
const ENVIRONMENT_LIMIT: i64 = 100;
/// Ten years: longer bans must be permanent, which needs R4 controls.
pub(crate) const MAX_MINUTES: u32 = 5_256_000;
const MAX_EVIDENCE_REF: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Expiry {
    Permanent,
    Minutes(u32),
}

/// Typed operator input for one staff command.
#[derive(Debug, Default)]
pub(crate) struct StaffInput {
    pub expiry: Option<Expiry>,
    /// The ban being lifted; only `staff.unban` names an existing sanction.
    pub sanction: Option<Uuid>,
    pub evidence_refs: Vec<String>,
}

impl StaffInput {
    /// Input no operation accepts, so a malformed form is refused and audited.
    pub(crate) fn refused() -> Self {
        Self {
            evidence_refs: vec![String::new()],
            ..Self::default()
        }
    }

    fn valid(&self, op: catalog::StaffOperation) -> bool {
        use catalog::StaffOperation::*;
        let expiry = match self.expiry {
            Some(Expiry::Minutes(minutes)) => (1..=MAX_MINUTES).contains(&minutes),
            _ => true,
        };
        expiry
            && self.expiry.is_some() == matches!(op, Ban | Namelock)
            && self.sanction.is_some() == (op == Unban)
            && self.evidence_refs.len() <= catalog::MAX_EVIDENCE_REFS
            && self.evidence_refs.iter().all(|value| valid_ref(value))
    }
}

/// An opaque evidence reference: never player text.
pub(super) fn valid_ref(value: &str) -> bool {
    (1..=MAX_EVIDENCE_REF).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}

pub(crate) fn is_staff(op: &catalog::GameOperation) -> bool {
    catalog::StaffOperation::lookup(op.name).is_some()
}

/// Nobody decides on a sanction or correction of a character they own, as in Support.
pub(crate) fn targets(op: &catalog::GameOperation, target: &Target, account: Uuid) -> bool {
    owner_bound(op) && target.account_ref.as_deref() == Some(&account.to_string())
}

/// An unconfirmed staff command has no revision yet; every other rule holds.
pub(super) fn parse_intent(op: &catalog::GameOperation, intent: &Intent) -> Result<(), Error> {
    let mut params = intent.params.clone();
    if is_staff(op) && intent.reason.is_none() {
        params["sanction_revision"] = 1.into();
    }
    parse_params(op, &params.to_string()).map(drop)
}

/// A dispatched character ban that is not known to be refused, expired or lifted.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct Liftable {
    pub sanction_id: String,
    pub expires_at: Option<String>,
}

/// Hold restore, issuance and portfolio authority without waiting, so an account
/// lock never waits for a publisher that may need the same account.
async fn lock_ownership(connection: &mut sqlx::PgConnection) -> Result<(), CommandError> {
    let restore = sqlx::query_scalar::<_, i16>(
        "SELECT id FROM character_restore_locks WHERE id=1 FOR SHARE NOWAIT",
    )
    .fetch_optional(&mut *connection)
    .await?;
    if restore.is_none()
        || !sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_xact_lock_shared(22005160000)")
            .fetch_one(&mut *connection)
            .await?
        || sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM character_restore_notices WHERE acknowledged_at IS NULL)",
        )
        .fetch_one(&mut *connection)
        .await?
        || sqlx::query("SELECT 1 FROM account_character_feed WHERE id=1 FOR SHARE NOWAIT")
            .fetch_optional(&mut *connection)
            .await?
            .is_none()
    {
        return Err(OWNER_UNAVAILABLE);
    }
    Ok(())
}

pub(super) const OWNER_UNAVAILABLE: CommandError =
    CommandError::Unavailable("commands-staff-owner-unavailable");

/// Lock the target account with the actors, then ownership authority, then RBAC.
pub(super) async fn authorize(
    commands: &Commands,
    tx: &mut Tx<'_>,
    context: CheckContext,
    accounts: &[Uuid],
    permissions: &[Permission],
) -> Result<(), CommandError> {
    rbac::authorize_mutation_with_resources_domain(
        tx,
        accounts,
        |connection| Box::pin(lock_ownership(connection)),
        &commands.authorizer(),
        context,
        permissions,
    )
    .await
}

pub(super) fn target_account(target: &Target) -> Result<Uuid, Error> {
    target
        .account_ref
        .as_deref()
        .and_then(|id| id.parse().ok())
        .ok_or(Error::InvalidInput)
}

pub(super) async fn prove_owner(tx: &mut Tx<'_>, target: &Target) -> Result<(), CommandError> {
    use oteryn_characters::ownership::{Ownership, ownership};
    let parse = |id: &Option<String>| id.as_deref().and_then(|id| id.parse::<Uuid>().ok());
    let world = parse(&target.world_id).ok_or(Error::InvalidInput)?;
    let character = parse(&target.character_id).ok_or(Error::InvalidInput)?;
    match ownership(tx, target_account(target)?, character).await {
        Ok(Ownership::Owner(cut)) if cut.world == world => Ok(()),
        _ => Err(OWNER_UNAVAILABLE),
    }
}

/// The one account the portfolio names; a suspended one still owns its characters. `prove_owner` settles ownership.
pub(super) async fn owner_of(
    connection: &mut sqlx::PgConnection,
    character: Uuid,
) -> Result<Uuid, CommandError> {
    let owners: Vec<Uuid> = sqlx::query_scalar(
        "SELECT c.account_id FROM account_characters c
         JOIN accounts a ON a.id=c.account_id AND a.status IN ('active','suspended')
         WHERE c.character_id=$1 ORDER BY c.account_id LIMIT 2",
    )
    .bind(character)
    .fetch_all(connection)
    .await?;
    match owners.as_slice() {
        [account] => Ok(*account),
        [] => Err(Error::NotFound.into()),
        _ => Err(OWNER_UNAVAILABLE),
    }
}

pub(super) async fn within_limits(
    tx: &mut Tx<'_>,
    action: &str,
    actor: Uuid,
) -> Result<(), CommandError> {
    // The RBAC fence is held, so concurrent staff commands cannot both pass.
    let (own, all): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE actor=$2), count(*) FROM audit_log
         WHERE action=$1 AND created_at>clock_timestamp()-interval '1 minute'",
    )
    .bind(action)
    .bind(actor)
    .fetch_one(&mut **tx)
    .await?;
    if own >= ACTOR_LIMIT || all >= ENVIRONMENT_LIMIT {
        return Err(CommandError::RateLimited);
    }
    Ok(())
}

pub(super) async fn staff_audit(
    tx: &mut Tx<'_>,
    id: Uuid,
    actor: Uuid,
    action: &str,
    target: &str,
    before: Value,
    after: Value,
) -> Result<(), Error> {
    audit::append(
        tx,
        audit::Entry {
            context: audit::AuditContext {
                actor: Some(actor),
                request_id: id,
            },
            action,
            target,
            before,
            after,
        },
    )
    .await?;
    Ok(())
}

fn refusal(error: &CommandError) -> &'static str {
    match error {
        CommandError::RateLimited => "rate_limited",
        CommandError::Sudo => "step_up_required",
        CommandError::Expired => "expired",
        CommandError::Superseded => "superseded",
        CommandError::Denied | CommandError::Authorization(rbac::Error::Denied) => "denied",
        CommandError::Store(Error::InvalidInput) => "invalid_input",
        CommandError::Store(Error::Conflict) => "conflict",
        CommandError::Store(Error::NotFound) => "not_found",
        CommandError::Store(Error::SelfApproval) => "self_approval",
        _ => "unavailable",
    }
}

impl Commands {
    /// Evidence for a refused staff action. Its own failure stays an error.
    pub(super) async fn audit_refusal(
        &self,
        context: CheckContext,
        id: Uuid,
        operation: &str,
        target: &str,
        stage: &str,
        error: &CommandError,
    ) -> Result<(), CommandError> {
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        staff_audit(
            &mut tx,
            id,
            context.account,
            if catalog::StaffOperation::lookup(operation).is_some() {
                REFUSED
            } else {
                correction::REFUSED
            },
            target,
            Value::Null,
            json!({"operation": operation, "stage": stage, "reason": refusal(error)}),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn audit_refused_decision(
        &self,
        context: CheckContext,
        id: Uuid,
        stage: &str,
        error: &CommandError,
    ) -> Result<(), CommandError> {
        let operation: Option<String> =
            sqlx::query_scalar("SELECT operation FROM admin_control_command_intents WHERE id=$1")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        match operation.filter(|name| {
            catalog::StaffOperation::lookup(name).is_some()
                || catalog::correction_operation(name).is_some()
        }) {
            Some(name) => {
                self.audit_refusal(context, id, &name, &id.to_string(), stage, error)
                    .await
            }
            None => Ok(()),
        }
    }

    pub(crate) async fn preview_staff(
        &self,
        context: CheckContext,
        operation: &str,
        world: &str,
        character: &str,
        input: &StaffInput,
    ) -> Result<Uuid, CommandError> {
        let op = self.operation(operation)?;
        let staff = catalog::StaffOperation::lookup(op.name).ok_or(Error::Disabled)?;
        let result = self
            .admit_staff(context, op, staff, (world, character), input)
            .await;
        if let Err(error) = &result {
            let target = match (world.parse::<Uuid>(), character.parse::<Uuid>()) {
                (Ok(world), Ok(character)) => format!("{world}/{character}"),
                _ => "invalid".into(),
            };
            self.audit_refusal(context, Uuid::now_v7(), op.name, &target, "preview", error)
                .await?;
        }
        result
    }

    async fn admit_staff(
        &self,
        context: CheckContext,
        op: &catalog::GameOperation,
        staff: catalog::StaffOperation,
        (world, character): (&str, &str),
        input: &StaffInput,
    ) -> Result<Uuid, CommandError> {
        let world: Uuid = world.parse().map_err(|_| Error::InvalidInput)?;
        let character: Uuid = character.parse().map_err(|_| Error::InvalidInput)?;
        // Permission comes first: an unauthorized actor learns nothing of the target.
        let permissions = required_permissions(op)?;
        for permission in &permissions {
            self.authorizer().check(context, *permission).await?;
        }
        if !input.valid(staff) {
            return Err(Error::InvalidInput.into());
        }
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        let account = owner_of(&mut tx, character).await?;
        authorize(self, &mut tx, context, &[account], &permissions).await?;
        if account == context.account {
            return Err(CommandError::Denied);
        }
        let target = Target {
            world_id: Some(world.to_string()),
            character_id: Some(character.to_string()),
            account_ref: Some(account.to_string()),
            node_id: None,
        };
        prove_owner(&mut tx, &target).await?;
        within_limits(&mut tx, ADMITTED, context.account).await?;
        self.check_live_agent(&mut tx, op, &target).await?;
        let sanction = match input.sanction {
            Some(sanction) => {
                if !liftable(&mut tx, world, character)
                    .await?
                    .iter()
                    .any(|ban| ban.sanction_id == sanction.to_string())
                {
                    return Err(Error::InvalidInput.into());
                }
                sanction
            }
            None => Uuid::now_v7(),
        };
        // The schema needs a revision; the real one is allocated on confirmation.
        let mut params = json!({
            "sanction_id": sanction,
            "sanction_revision": 1,
            "evidence_refs": input.evidence_refs,
        });
        match input.expiry {
            Some(Expiry::Permanent) => params["expires_at"] = Value::Null,
            Some(Expiry::Minutes(minutes)) => {
                let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
                    .fetch_one(&mut *tx)
                    .await?;
                params["expires_at"] = stamp(now + Duration::minutes(minutes.into()))?.into();
            }
            None => {}
        }
        let mut params = parse_params(op, &params.to_string())?;
        validate_target(op, &target, &params)?;
        if let Some(params) = params.as_object_mut() {
            params.remove("sanction_revision");
        }
        let id = self
            .insert_preview(&mut tx, context, op, &target, &params, None)
            .await?;
        staff_audit(
            &mut tx,
            id,
            context.account,
            ADMITTED,
            &format!("{world}/{character}"),
            Value::Null,
            json!({
                "operation": op.name, "risk": catalog::risk(op, &params),
                "sanction_id": sanction,
                "expires_at": params.get("expires_at"),
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(id)
    }

    /// Recheck the facts a preview was built on before it can take effect. Only a
    /// confirmation takes the next revision, in the transaction that signs for Game.
    pub(super) async fn require_staff_intent(
        &self,
        tx: &mut Tx<'_>,
        intent: &mut Intent,
        now: OffsetDateTime,
        confirming: bool,
    ) -> Result<(), CommandError> {
        let target = &intent.target.0;
        prove_owner(tx, target).await?;
        let account = target_account(target)?;
        let current = lock_revision(tx, account).await?;
        // A newer confirmed decision supersedes this one; Game would refuse it.
        if !confirming && intent.params["sanction_revision"].as_i64() != Some(current) {
            return Err(CommandError::Superseded);
        }
        if let Some(raw) = intent.params["expires_at"].as_str()
            && OffsetDateTime::parse(raw, &Rfc3339).map_err(|_| Error::InvalidInput)? <= now
        {
            return Err(CommandError::Expired);
        }
        if confirming {
            let revision = current + 1;
            // The column bounds the counter; an exhausted one refuses the command.
            sqlx::query("UPDATE support_sanction_counters SET revision=$2 WHERE account_id=$1")
                .bind(account)
                .bind(revision)
                .execute(&mut **tx)
                .await?;
            intent.params["sanction_revision"] = revision.into();
            staff_audit(
                tx,
                intent.id,
                intent.requester,
                NUMBERED,
                &intent.id.to_string(),
                json!({"sanction_revision": current}),
                json!({
                    "sanction_revision": revision,
                    "params_digest": digest(&intent.params)?,
                }),
            )
            .await?;
        }
        Ok(())
    }

    pub(super) async fn record_staff_dispatch(
        &self,
        tx: &mut Tx<'_>,
        intent: &Intent,
        op: &catalog::GameOperation,
        approver: Option<Uuid>,
    ) -> Result<(), CommandError> {
        within_limits(tx, DISPATCHED, intent.requester).await?;
        staff_audit(
            tx,
            intent.id,
            intent.requester,
            DISPATCHED,
            &intent.id.to_string(),
            json!({"dispatched": false}),
            json!({
                "dispatched": true, "operation": op.name,
                "risk": catalog::risk(op, &intent.params), "approver": approver,
                "sanction_id": intent.params["sanction_id"],
                "sanction_revision": intent.params["sanction_revision"],
                "params_digest": digest(&intent.params)?,
            }),
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn liftable_bans(
        &self,
        world: Uuid,
        character: Uuid,
    ) -> Result<Vec<Liftable>, CommandError> {
        let mut connection = self.pool.acquire().await?;
        liftable(&mut connection, world, character).await
    }
}

/// Newest first. A lift counts only once Game confirmed it.
async fn liftable(
    connection: &mut sqlx::PgConnection,
    world: Uuid,
    character: Uuid,
) -> Result<Vec<Liftable>, CommandError> {
    Ok(sqlx::query_as(
        "SELECT ban.params->>'sanction_id' AS sanction_id, ban.params->>'expires_at' AS expires_at
         FROM admin_control_command_intents ban
         JOIN admin_control_requests sent ON sent.request_id=ban.dispatched
         WHERE ban.operation='staff.ban'
           AND sent.status NOT IN ('failed','rejected','cancelled')
           AND CASE WHEN ban.operation='staff.ban' AND ban.params->>'expires_at' IS NOT NULL
               THEN (ban.params->>'expires_at')::timestamptz>clock_timestamp() ELSE true END
           AND ban.target->>'world_id'=$1 AND ban.target->>'character_id'=$2
           AND NOT EXISTS (
             SELECT 1 FROM admin_control_command_intents lift
             JOIN admin_control_requests r ON r.request_id=lift.dispatched AND r.status='succeeded'
             WHERE lift.operation='staff.unban' AND lift.target->>'character_id'=$2
               AND lift.params->>'sanction_id'=ban.params->>'sanction_id')
         ORDER BY ban.created_at DESC, ban.id DESC LIMIT 50",
    )
    .bind(world.to_string())
    .bind(character.to_string())
    .fetch_all(connection)
    .await?)
}

/// The per-account sanction revision shared with Platform sanctions. The caller
/// holds the account row, as every other allocator of this counter does.
async fn lock_revision(tx: &mut Tx<'_>, account: Uuid) -> Result<i64, CommandError> {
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
