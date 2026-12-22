//! Browser dispatch of the accepted staff corrections of one character.
//!
//! The server resolves the owner account and proves the character state the
//! operator saw. A correction carries no paid service: it never touches a wallet.
use super::*;
use oteryn_characters::services::{self, Services, StaffView};

const ADMITTED: &str = "console.command.correction_admitted";
const DISPATCHED: &str = "console.command.correction_dispatched";
pub(super) const REFUSED: &str = "console.command.correction_refused";
const STATE_UNAVAILABLE: CommandError =
    CommandError::Unavailable("commands-character-state-unavailable");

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
            && self.expected_revision > 0
            && staff::valid_ref(&self.evidence_ref)
            && self.namelock.is_none_or(|lock| lock.revision > 0)
    }

    fn params(&self) -> Value {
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

fn state(view: &StaffView) -> Value {
    json!({"name": view.name, "character_revision": view.character_revision.to_string()})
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

    /// Prove the owner and the exact character revision the command names.
    pub(super) async fn require_correction(
        &self,
        tx: &mut Tx<'_>,
        target: &Target,
        params: &Value,
    ) -> Result<StaffView, CommandError> {
        staff::prove_owner(tx, target).await?;
        let view = self.character_state(tx, target).await?;
        if params["expected_character_revision"].as_str()
            != Some(&view.character_revision.to_string())
        {
            return Err(Error::Conflict.into());
        }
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
        let op = self.command(catalog::RENAME)?;
        let result = self
            .admit_rename(context, op, (world, character), input)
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

    async fn admit_rename(
        &self,
        context: CheckContext,
        op: &catalog::GameOperation,
        (world, character): (&str, &str),
        input: &RenameInput,
    ) -> Result<Uuid, CommandError> {
        let world: Uuid = world.parse().map_err(|_| Error::InvalidInput)?;
        let character: Uuid = character.parse().map_err(|_| Error::InvalidInput)?;
        // Permission comes first: an unauthorized actor learns nothing of the target.
        let permissions = required_permissions(op)?;
        for permission in &permissions {
            self.authorizer().check(context, *permission).await?;
        }
        if !input.valid() {
            return Err(Error::InvalidInput.into());
        }
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        let account = staff::owner_of(&mut tx, character).await?;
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
        let params = parse_params(op, &input.params().to_string())?;
        validate_target(op, &target, &params)?;
        let before = self.require_correction(&mut tx, &target, &params).await?;
        if before.name == input.requested_name {
            return Err(Error::InvalidInput.into());
        }
        staff::within_limits(&mut tx, ADMITTED, context.account).await?;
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
            state(&before),
            json!({"operation": op.name, "risk": catalog::risk(op, &params), "params": params}),
        )
        .await?;
        tx.commit().await?;
        Ok(id)
    }

    /// The Game receipt holds the final name; this row holds what was asked of it.
    pub(super) async fn record_correction_dispatch(
        &self,
        tx: &mut Tx<'_>,
        intent: &Intent,
        op: &catalog::GameOperation,
        approver: Option<Uuid>,
    ) -> Result<(), CommandError> {
        let before = self
            .require_correction(tx, &intent.target.0, &intent.params)
            .await?;
        staff::within_limits(tx, DISPATCHED, intent.requester).await?;
        staff::staff_audit(
            tx,
            intent.id,
            intent.requester,
            DISPATCHED,
            &intent.id.to_string(),
            state(&before),
            json!({
                "operation": op.name, "risk": catalog::risk(op, &intent.params),
                "approver": approver, "params": intent.params,
            }),
        )
        .await?;
        Ok(())
    }
}
