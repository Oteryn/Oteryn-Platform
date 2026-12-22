//! Browser dispatch of the accepted staff corrections of one character.
//!
//! The server resolves the owner account and proves that the character is live
//! and free: no deletion, unfinished owner service or Bazaar custody. A rename
//! also proves the character revision the operator saw. Platform holds no appearance, inventory or loss
//! state: Game checks the revisions those corrections name. A correction
//! carries no paid service: it never touches a wallet.
use super::*;
use oteryn_characters::services::{self, Services, StaffView};

pub(super) const ADMITTED: &str = "console.command.correction_admitted";
pub(super) const DISPATCHED: &str = "console.command.correction_dispatched";
pub(super) const REFUSED: &str = "console.command.correction_refused";
const STATE_UNAVAILABLE: CommandError =
    CommandError::Unavailable("commands-character-state-unavailable");

const MAX_TOKEN: usize = 128;

/// The moderation decision a rename answers.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NamelockRef {
    pub stream: Uuid,
    pub revision: u64,
}

/// Typed operator input for `character.rename.staff`.
#[derive(Debug, Default)]
pub(crate) struct RenameInput {
    pub requested_name: String,
    /// The revision shown with the current name on the form.
    pub expected_revision: u64,
    pub evidence_ref: String,
    pub namelock: Option<NamelockRef>,
}

impl RenameInput {
    fn valid(&self) -> bool {
        services::valid_requested_name(&self.requested_name)
            && oteryn_characters::name_policy::check(&self.requested_name).is_ok()
            && self.expected_revision > 0
            && staff::valid_ref(&self.evidence_ref)
            && self.namelock.is_none_or(|lock| lock.revision > 0)
    }

    pub(super) fn params(&self) -> Value {
        let mut params = json!({
            "expected_character_revision": self.expected_revision.to_string(),
            "requested_name": self.requested_name,
            "evidence_ref": self.evidence_ref,
        });
        if let Some(lock) = self.namelock {
            params["namelock_ref"] = json!({
                "sanction_stream_id": lock.stream,
                "decision_revision": lock.revision.to_string(),
            });
        }
        params
    }
}

/// Keys, references and revisions that Game issues and Platform only passes on.
fn valid_token(value: &str) -> bool {
    (1..=MAX_TOKEN).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
}

/// The pinned schema bounds numbers but leaves every text open.
fn valid_text(op: &catalog::GameOperation, params: &Value) -> bool {
    op.name == catalog::RENAME
        || params
            .as_object()
            .is_some_and(|fields| fields.values().filter_map(Value::as_str).all(valid_token))
}

/// What Platform can state about the target before the correction: the
/// published character for a rename, else the revisions the operator named.
fn before(op: &catalog::GameOperation, view: &StaffView, params: &Value) -> Value {
    if op.name == catalog::RENAME {
        return json!({"name": view.name, "character_revision": view.character_revision.to_string()});
    }
    if op.name == catalog::PLACEMENT {
        return json!({
            "world_id": view.world_id,
            // Platform holds no Channel: this is the one the operator named.
            "channel_id": params["placement"]["expected_from_channel_id"],
            "character_revision": view.character_revision.to_string(),
        });
    }
    params
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, _)| name.starts_with("expected_"))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

pub(crate) fn is_correction(op: &catalog::GameOperation) -> bool {
    catalog::correction_operation(op.name).is_some()
}

fn state_error(error: &oteryn_characters::commands::Error) -> CommandError {
    match error {
        oteryn_characters::commands::Error::Conflict => {
            CommandError::Unavailable("commands-character-busy")
        }
        _ => STATE_UNAVAILABLE,
    }
}

impl Commands {
    #[cfg(test)]
    pub(crate) fn with_character_services(mut self, settings: services::Settings) -> Self {
        self.services = settings;
        self
    }

    async fn character_state(
        &self,
        tx: &mut Tx<'_>,
        target: &Target,
    ) -> Result<StaffView, CommandError> {
        let parse = |id: &Option<String>| id.as_deref().and_then(|id| id.parse::<Uuid>().ok());
        let world = parse(&target.world_id).ok_or(Error::InvalidInput)?;
        let character = parse(&target.character_id).ok_or(Error::InvalidInput)?;
        let view = Services::new(self.pool.clone(), self.services.clone())
            .staff_view(tx, staff::target_account(target)?, character)
            .await
            .map_err(|error| state_error(&error))?;
        if view.world_id != world {
            return Err(STATE_UNAVAILABLE);
        }
        Ok(view)
    }

    /// Prove the owner, a free character and, for a rename or a placement, the
    /// exact revision it names.
    pub(super) async fn require_correction(
        &self,
        tx: &mut Tx<'_>,
        op: &catalog::GameOperation,
        target: &Target,
        params: &Value,
    ) -> Result<StaffView, CommandError> {
        let placing = op.name == catalog::PLACEMENT;
        if placing && !placement::moves_target(target, params) {
            return Err(Error::InvalidInput.into());
        }
        staff::prove_owner(tx, target).await?;
        let view = self.character_state(tx, target).await?;
        if (placing || op.name == catalog::RENAME)
            && params["expected_character_revision"].as_str()
                != Some(&view.character_revision.to_string())
        {
            return Err(CommandError::StaleRevision);
        }
        if placing {
            placement::require_unused(tx, target, params).await?;
        }
        // Without a known uncertainty the published view above is refused already.
        let uncertainty = self
            .services
            .clock_uncertainty_seconds
            .ok_or(STATE_UNAVAILABLE)?;
        placement::require_settled(tx, target, placing, view.character_revision, uncertainty)
            .await?;
        Ok(view)
    }

    /// What the form shows. The caller has checked the operator's permission.
    pub(crate) async fn correction_subject(
        &self,
        world: Uuid,
        character: Uuid,
    ) -> Result<StaffView, CommandError> {
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        let target = Target {
            world_id: Some(world.to_string()),
            character_id: Some(character.to_string()),
            account_ref: Some(staff::owner_of(&mut tx, character).await?.to_string()),
            node_id: None,
        };
        let view = self.character_state(&mut tx, &target).await;
        tx.rollback().await?;
        view
    }

    pub(crate) async fn preview_rename(
        &self,
        context: CheckContext,
        world: &str,
        character: &str,
        input: &RenameInput,
    ) -> Result<Uuid, CommandError> {
        let params = input.valid().then(|| input.params());
        self.preview_correction(context, catalog::RENAME, (world, character), params)
            .await
    }

    /// `None` parameters are a form that could not be read: refused and audited.
    pub(crate) async fn preview_correction(
        &self,
        context: CheckContext,
        operation: &str,
        (world, character): (&str, &str),
        params: Option<Value>,
    ) -> Result<Uuid, CommandError> {
        let op = self
            .command(operation)
            .ok()
            .filter(|op| is_correction(op))
            .ok_or(Error::Disabled)?;
        let result = self
            .admit_correction(context, op, (world, character), params)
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

    async fn admit_correction(
        &self,
        context: CheckContext,
        op: &catalog::GameOperation,
        (world, character): (&str, &str),
        params: Option<Value>,
    ) -> Result<Uuid, CommandError> {
        let world: Uuid = world.parse().map_err(|_| Error::InvalidInput)?;
        let character: Uuid = character.parse().map_err(|_| Error::InvalidInput)?;
        // Permission comes first: an unauthorized actor learns nothing of the target.
        let permissions = required_permissions(op)?;
        for permission in &permissions {
            self.authorizer().check(context, *permission).await?;
        }
        let mut params = params.ok_or(Error::InvalidInput)?;
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        let account = staff::owner_of(&mut tx, character).await?;
        if op.name == catalog::PLACEMENT
            && let Some(fields) = params.as_object_mut()
        {
            fields.insert("account_id".into(), json!(account));
        }
        let params = parse_params(op, &params.to_string())?;
        if !valid_text(op, &params) {
            return Err(Error::InvalidInput.into());
        }
        staff::authorize(self, &mut tx, context, &[account], &permissions).await?;
        if account == context.account {
            return Err(CommandError::Denied);
        }
        let target = Target {
            world_id: Some(world.to_string()),
            character_id: Some(character.to_string()),
            account_ref: Some(account.to_string()),
            node_id: None,
        };
        validate_target(op, &target, &params)?;
        let view = self
            .require_correction(&mut tx, op, &target, &params)
            .await?;
        if params["requested_name"].as_str() == Some(view.name.as_str()) {
            return Err(Error::InvalidInput.into());
        }
        staff::admission_limit(&mut tx, context.account).await?;
        self.check_live_agent(&mut tx, op, &target).await?;
        let id = self
            .insert_preview(&mut tx, context, op, &target, &params, None)
            .await?;
        staff::staff_audit(
            &mut tx,
            id,
            context.account,
            ADMITTED,
            &format!("{world}/{character}"),
            before(op, &view, &params),
            json!({"operation": op.name, "risk": catalog::risk(op, &params), "params": params}),
        )
        .await?;
        tx.commit().await?;
        Ok(id)
    }

    /// The Game receipt holds the result; this row holds what was asked of it.
    pub(super) async fn record_correction_dispatch(
        &self,
        tx: &mut Tx<'_>,
        intent: &Intent,
        op: &catalog::GameOperation,
        approver: Option<Uuid>,
    ) -> Result<(), CommandError> {
        placement::serialize(tx, &intent.target.0).await?;
        let mut record = json!({
            "operation": op.name, "risk": catalog::risk(op, &intent.params),
            "params": intent.params,
        });
        if single_operator(op.name) {
            record["executed_by"] = json!(intent.requester);
        } else {
            record["approver"] = json!(approver);
        }
        let view = self
            .require_correction(tx, op, &intent.target.0, &intent.params)
            .await?;
        staff::dispatch_limit(tx, intent.requester).await?;
        staff::staff_audit(
            tx,
            intent.id,
            intent.requester,
            DISPATCHED,
            &intent.id.to_string(),
            before(op, &view, &intent.params),
            record,
        )
        .await?;
        Ok(())
    }
}
