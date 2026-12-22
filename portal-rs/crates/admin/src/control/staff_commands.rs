//! Browser dispatch of the accepted `staff.*` v1 profiles.
//!
//! Only CHARACTER scope is dispatched here: Platform sanctions and the
//! enforcement stream own ACCOUNT scope (GPO-15). The server supplies the
//! account, sanction identity, revision and expiry; the browser never does.
use super::*;

pub(super) const ADMITTED: &str = "console.command.staff_admitted";
const NUMBERED: &str = "console.command.staff_numbered";
const DISPATCHED: &str = "console.command.staff_dispatched";
const REFUSED: &str = "console.command.staff_refused";
/// Accepted profile limits: 10 a minute for one actor, 100 for the environment.
const ACTOR_LIMIT: i64 = 10;
const ENVIRONMENT_LIMIT: i64 = 100;
/// Ten years: longer bans must be permanent, which needs R4 controls.
pub(crate) const MAX_MINUTES: u32 = 5_256_000;
/// A temporary ban waits for a second person, so a shorter one could end first.
pub(crate) const MIN_BAN_MINUTES: u32 = 30;
/// The requested duration, stored until the confirmation turns it into `expires_at`.
const DURATION: &str = "expires_in_minutes";
/// Bans on one page of the lift form.
const BAN_PAGE: usize = 50;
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

pub(crate) fn min_minutes(op: catalog::StaffOperation) -> u32 {
    match op {
        catalog::StaffOperation::Ban => MIN_BAN_MINUTES,
        _ => 1,
    }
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
            Some(Expiry::Minutes(minutes)) => (min_minutes(op)..=MAX_MINUTES).contains(&minutes),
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

/// An unconfirmed staff command has no revision and no end yet; every other rule holds.
pub(super) fn parse_intent(op: &catalog::GameOperation, intent: &Intent) -> Result<(), Error> {
    let mut params = intent.params.clone();
    if is_staff(op) && intent.reason.is_none() {
        params["sanction_revision"] = 1.into();
        set_expiry(&mut params, OffsetDateTime::now_utc())?;
    }
    parse_params(op, &params.to_string()).map(drop)
}

/// Turn a stored duration into the instant Game needs, counted from `now`.
fn set_expiry(params: &mut Value, now: OffsetDateTime) -> Result<(), Error> {
    if let Some(params) = params.as_object_mut()
        && let Some(minutes) = params.remove(DURATION)
    {
        let minutes = minutes.as_i64().ok_or(Error::InvalidInput)?;
        let expires_at = stamp(now + Duration::minutes(minutes))?;
        params.insert("expires_at".into(), expires_at.into());
    }
    Ok(())
}

/// What a confirmation is bound to. The confirmation itself sets the revision and
/// the end of a temporary sanction, so a repeated one must not depend on them. The
/// duration cannot change: no path updates the params of an unconfirmed intent.
pub(super) fn requested_params(params: &Value) -> Value {
    let mut params = params.clone();
    if let Some(params) = params.as_object_mut() {
        params.remove("sanction_revision");
        let ends = params.remove(DURATION).is_some()
            || params.get("expires_at").is_some_and(Value::is_string);
        if ends {
            params.insert("expires_at".into(), "temporary".into());
        }
    }
    params
}

/// A dispatched character ban that is not known to be refused, expired or lifted.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct Liftable {
    pub id: Uuid,
    pub sanction_id: String,
    pub expires_at: Option<String>,
}

/// One page of bans, newest first, and where the next page starts.
#[derive(Debug, Default)]
pub(crate) struct Bans {
    pub shown: Vec<Liftable>,
    pub older: Option<Uuid>,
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
pub(crate) async fn owner_of(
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

// The statement time is stable, so the index on `created_at` bounds the scan.
pub(super) const RECENT: &str = "SELECT count(*) FILTER (WHERE actor=$2), count(*) FROM audit_log
     WHERE action=ANY($1) AND created_at>statement_timestamp()-interval '1 minute'";

/// Sanctions and corrections of one operator count together.
const ADMISSIONS: [&str; 2] = [ADMITTED, correction::ADMITTED];
const DISPATCHES: [&str; 2] = [DISPATCHED, correction::DISPATCHED];

pub(super) async fn admission_limit(tx: &mut Tx<'_>, actor: Uuid) -> Result<(), CommandError> {
    within_limits(tx, ADMISSIONS, actor).await
}

pub(super) async fn dispatch_limit(tx: &mut Tx<'_>, actor: Uuid) -> Result<(), CommandError> {
    within_limits(tx, DISPATCHES, actor).await
}

async fn within_limits(
    tx: &mut Tx<'_>,
    actions: [&str; 2],
    actor: Uuid,
) -> Result<(), CommandError> {
    // The RBAC fence is held, so concurrent staff commands cannot both pass.
    let (own, all): (i64, i64) = sqlx::query_as(RECENT)
        .bind(actions)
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
        CommandError::StaleRevision => "stale_revision",
        CommandError::CorrectionOpen => "correction_open",
        CommandError::Unpublished => "correction_unpublished",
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
        admission_limit(&mut tx, context.account).await?;
        self.check_live_agent(&mut tx, op, &target).await?;
        let sanction = match input.sanction {
            Some(sanction) => {
                // Looked up by its ID: the displayed list is only one page.
                if liftable(&mut tx, world, character, Some(sanction), None, 1)
                    .await?
                    .is_empty()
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
            Some(Expiry::Minutes(minutes)) => params[DURATION] = minutes.into(),
            None => {}
        }
        // Checked as it would be sent now; the confirmation sets the real end.
        let mut wire = params.clone();
        set_expiry(&mut wire, OffsetDateTime::now_utc())?;
        validate_target(op, &target, &parse_params(op, &wire.to_string())?)?;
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
                "expires_in_minutes": params.get(DURATION),
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(id)
    }

    /// Recheck the facts a preview was built on before it can take effect. Only a
    /// confirmation takes the next revision and starts the duration, in the
    /// transaction that signs for Game.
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
        if confirming {
            set_expiry(&mut intent.params, now)?;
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
                    "expires_at": intent.params.get("expires_at"),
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
        dispatch_limit(tx, intent.requester).await?;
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
        before: Option<Uuid>,
    ) -> Result<Bans, CommandError> {
        let mut connection = self.pool.acquire().await?;
        let limit = BAN_PAGE as i64 + 1;
        let mut shown = liftable(&mut connection, world, character, None, before, limit).await?;
        let more = shown.len() > BAN_PAGE;
        shown.truncate(BAN_PAGE);
        let older = shown.last().filter(|_| more).map(|ban| ban.id);
        Ok(Bans { shown, older })
    }
}

/// Newest first, optionally one sanction or those before an earlier command. A lift
/// counts only once Game confirmed it.
async fn liftable(
    connection: &mut sqlx::PgConnection,
    world: Uuid,
    character: Uuid,
    sanction: Option<Uuid>,
    before: Option<Uuid>,
    limit: i64,
) -> Result<Vec<Liftable>, CommandError> {
    Ok(sqlx::query_as(
        "SELECT ban.id, ban.params->>'sanction_id' AS sanction_id, ban.params->>'expires_at' AS expires_at
         FROM admin_control_command_intents ban
         JOIN admin_control_requests sent ON sent.request_id=ban.dispatched
         WHERE ban.operation='staff.ban'
           AND sent.status NOT IN ('failed','rejected','cancelled')
           AND CASE WHEN ban.operation='staff.ban' AND ban.params->>'expires_at' IS NOT NULL
               THEN (ban.params->>'expires_at')::timestamptz>clock_timestamp() ELSE true END
           AND ban.target->>'world_id'=$1 AND ban.target->>'character_id'=$2
           AND ($3::text IS NULL OR ban.params->>'sanction_id'=$3)
           AND ($4::uuid IS NULL OR (ban.created_at,ban.id)<(
             SELECT created_at,id FROM admin_control_command_intents WHERE id=$4))
           AND NOT EXISTS (
             SELECT 1 FROM admin_control_command_intents lift
             JOIN admin_control_requests r ON r.request_id=lift.dispatched AND r.status='succeeded'
             WHERE lift.operation='staff.unban' AND lift.target->>'character_id'=$2
               AND lift.params->>'sanction_id'=ban.params->>'sanction_id')
         ORDER BY ban.created_at DESC, ban.id DESC LIMIT $5",
    )
    .bind(world.to_string())
    .bind(character.to_string())
    .bind(sanction.map(|id| id.to_string()))
    .bind(before)
    .bind(limit)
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
