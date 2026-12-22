//! Version two commands share the issuer lock, identity namespace and restore history.
use super::{Error, ISSUER, Sex, storage, wire::*};
use oteryn_internal_api::canonical::Value;
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

type BindingFields = Vec<(&'static str, Value)>;

pub const SCHEDULE: &str = "ScheduleCharacterDeletion";
pub const CANCEL: &str = "CancelCharacterDeletion";
pub const RENAME: &str = "RenameCharacter";
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Schedule,
    Cancel { deletion_operation_id: Uuid },
    Rename { requested_name: String },
}
impl Action {
    pub fn command(&self) -> &'static str {
        match self {
            Self::Schedule => SCHEDULE,
            Self::Cancel { .. } => CANCEL,
            Self::Rename { .. } => RENAME,
        }
    }
    fn variant(&self) -> &'static str {
        match self {
            Self::Schedule => "PLATFORM_USER_DELETE",
            Self::Cancel { .. } => "PLATFORM_USER_CANCEL_DELETE",
            Self::Rename { .. } => "PLATFORM_USER_RENAME",
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Intent<A = Action> {
    pub character_id: Uuid,
    pub account_id: Uuid,
    pub expected_character_revision: u64,
    pub action: A,
}
impl<A> Intent<A> {
    fn subject_fields(&self) -> Result<BindingFields, Error> {
        uuid(&self.character_id.to_string())?;
        uuid(&self.account_id.to_string())?;
        counter(&self.expected_character_revision.to_string(), false)?;
        Ok(vec![
            ("character_id", text(self.character_id)),
            ("account_id", text(self.account_id)),
            (
                "expected_character_revision",
                text(self.expected_character_revision),
            ),
        ])
    }
}
impl Intent {
    fn binding(&self) -> Result<BindingFields, Error> {
        let mut fields = self.subject_fields()?;
        let action_field = match &self.action {
            Action::Schedule => None,
            Action::Cancel {
                deletion_operation_id,
            } => {
                uuid(&deletion_operation_id.to_string())?;
                Some(("deletion_operation_id", text(deletion_operation_id)))
            }
            Action::Rename { requested_name } => {
                name(requested_name)?;
                Some(("requested_name", text(requested_name)))
            }
        };
        fields.extend(action_field);
        Ok(fields)
    }
}
/// The caller must authorize ownership and reserve the price in this same transaction.
/// On any error roll back. Returns the existing operation for an exact retry.
pub async fn enqueue_in(
    tx: &mut Transaction<'_, Postgres>,
    decision: Uuid,
    key: &str,
    intent: &Intent,
) -> Result<super::CommandStatus, Error> {
    uuid(&decision.to_string())?;
    if key.is_empty() || key.len() > 191 || !key.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(Error::BadInput);
    }
    let binding = intent.binding()?;
    let binding_json = encode(&object(binding.clone()))?;
    sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
        .execute(&mut **tx)
        .await?;
    if let Some(row)=sqlx::query("SELECT id,command,intent_json,receipt_json,binding_json,issuer_decision_id FROM character_commands WHERE request_key=$1").bind(key).fetch_optional(&mut **tx).await? {
        if row.try_get::<String,_>("command")? != intent.action.command() || row.try_get::<String,_>("binding_json")? != binding_json || row.try_get::<Uuid,_>("issuer_decision_id")? != decision { return Err(Error::Conflict); }
        return storage::service_status(row);
    }
    let issued = issue_time(tx).await?;
    let id = Uuid::now_v7();
    let revision = insert_intent_in(
        tx,
        id,
        decision,
        key,
        intent.action.command(),
        intent.account_id,
        binding_json,
    )
    .await?;
    let expires = issued.checked_add(300).ok_or(Error::Unavailable)?;
    let raw = encode_intent(
        intent.action.command(),
        intent.action.variant(),
        IntentEnvelope {
            issuer_decision_id: decision,
            source_revision: revision,
            operation_id: id,
            issued_at_source: issued,
            expires_at_source: expires,
        },
        binding,
    )?;
    save_intent_in(tx, id, &raw).await?;
    Ok(super::CommandStatus {
        operation_id: id,
        command: intent.action.command().into(),
        intent_json: raw,
        receipt_json: None,
    })
}
async fn issue_time(tx: &mut Transaction<'_, Postgres>) -> Result<u64, Error> {
    let issued: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
            .fetch_one(&mut **tx)
            .await?;
    u64::try_from(issued)
        .ok()
        .filter(|n| *n > 0)
        .ok_or(Error::Unavailable)
}

/// The caller holds the publication lock through commit.
async fn insert_intent_in(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    decision: Uuid,
    key: &str,
    command: &str,
    account: Uuid,
    binding: String,
) -> Result<u64, Error> {
    if storage::pending_count(tx).await? >= 40 {
        return Err(Error::BacklogFull);
    }
    if matches!(command, RENAME | SEX_CHANGE) && store_change_open(tx, &binding).await? {
        return Err(Error::Conflict);
    }
    let revision: i64 = sqlx::query_scalar(
        "INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json)
         VALUES ($1,$2,$3,$4,$5,$6,'') RETURNING source_revision",
    )
    .bind(id).bind(decision).bind(key).bind(command).bind(account).bind(binding)
    .fetch_one(&mut **tx).await?;
    let behind: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM character_commands WHERE source_revision > $1)",
    )
    .bind(revision)
    .fetch_one(&mut **tx)
    .await?;
    if behind || revision <= 0 {
        return Err(Error::Unavailable);
    }
    u64::try_from(revision).map_err(|_| Error::Unavailable)
}

/// A paid Store name or sex change of the same character is undecided. The Store
/// purchase makes the opposite check under the shared publication lock.
async fn store_change_open(
    tx: &mut Transaction<'_, Postgres>,
    binding: &str,
) -> Result<bool, Error> {
    let store: bool =
        sqlx::query_scalar("SELECT to_regclass('store_fulfilment_units') IS NOT NULL")
            .fetch_one(&mut **tx)
            .await?;
    if !store {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT FROM store_fulfilment_units u
             JOIN store_operations o USING(entitlement_id)
             JOIN store_order_lines l USING(line_id) JOIN store_orders s USING(order_id)
             WHERE u.unit_kind='SERVICE'
               AND u.grant_key IN ('store:character-name-change','store:character-sex-change')
               AND o.operation_kind='DELIVER' AND o.state IN ('PENDING','REOPENED')
               AND s.character_id=($1::jsonb->>'character_id')::uuid)",
    )
    .bind(binding)
    .fetch_one(&mut **tx)
    .await?)
}

async fn save_intent_in(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    raw: &str,
) -> Result<(), Error> {
    sqlx::query("UPDATE character_commands SET intent_json=$2 WHERE id=$1")
        .bind(id)
        .bind(raw)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub const WORLD_TRANSFER: &str = "TransferCharacterWorld";
pub const SEX_CHANGE: &str = "ChangeCharacterSex";
pub const WORLD_TRANSFER_CAPABILITY: &str = "oteryn.character-authority.world-transfer.v2";
pub const SEX_CHANGE_CAPABILITY: &str = "oteryn.character-authority.sex-change.v2";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionalCommand {
    WorldTransfer,
    SexChange,
}
impl OptionalCommand {
    pub(crate) fn from_wire(command: &str) -> Option<Self> {
        match command {
            WORLD_TRANSFER => Some(Self::WorldTransfer),
            SEX_CHANGE => Some(Self::SexChange),
            _ => None,
        }
    }

    pub fn command(self) -> &'static str {
        match self {
            Self::WorldTransfer => WORLD_TRANSFER,
            Self::SexChange => SEX_CHANGE,
        }
    }
}

/// Explicit protocol selections from the caller's configured capability set.
/// Keep the selected codec for outstanding operations when disabling fresh submissions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OptionalCapabilities {
    world_transfer: bool,
    sex_change: bool,
}
impl OptionalCapabilities {
    pub fn from_configured(capabilities: &[&str]) -> Self {
        Self {
            world_transfer: capabilities.contains(&WORLD_TRANSFER_CAPABILITY),
            sex_change: capabilities.contains(&SEX_CHANGE_CAPABILITY),
        }
    }

    pub fn permits(self, command: OptionalCommand) -> bool {
        match command {
            OptionalCommand::WorldTransfer => self.world_transfer,
            OptionalCommand::SexChange => self.sex_change,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionalAction {
    WorldTransfer {
        expected_from_world_id: Uuid,
        target_world_id: Uuid,
    },
    SexChange {
        requested_sex: Sex,
    },
}
impl OptionalAction {
    pub fn command(&self) -> OptionalCommand {
        match self {
            Self::WorldTransfer { .. } => OptionalCommand::WorldTransfer,
            Self::SexChange { .. } => OptionalCommand::SexChange,
        }
    }
}

/// Stable issuer metadata for an already allocated v2 operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntentEnvelope {
    pub issuer_decision_id: Uuid,
    pub source_revision: u64,
    pub operation_id: Uuid,
    pub issued_at_source: u64,
    pub expires_at_source: u64,
}

impl Intent<OptionalAction> {
    /// Build placement or sex-change bytes for the caller's immutable intent.
    pub fn encode(
        &self,
        capabilities: OptionalCapabilities,
        envelope: IntentEnvelope,
    ) -> Result<String, Error> {
        let command = self.action.command();
        if !capabilities.permits(command) {
            return Err(Error::Unavailable);
        }
        uuid(&envelope.issuer_decision_id.to_string())?;
        uuid(&envelope.operation_id.to_string())?;
        if envelope.source_revision == 0
            || envelope.issued_at_source == 0
            || !(1..=300).contains(
                &envelope
                    .expires_at_source
                    .saturating_sub(envelope.issued_at_source),
            )
        {
            return Err(Error::BadInput);
        }
        let (variant, fields) = self.optional_binding()?;
        encode_intent(command.command(), variant, envelope, fields)
    }

    fn optional_binding(&self) -> Result<(&'static str, BindingFields), Error> {
        let mut fields = self.subject_fields()?;
        let variant = match self.action {
            OptionalAction::WorldTransfer {
                expected_from_world_id,
                target_world_id,
            } => {
                uuid(&expected_from_world_id.to_string())?;
                uuid(&target_world_id.to_string())?;
                if expected_from_world_id == target_world_id {
                    return Err(Error::BadInput);
                }
                fields.extend([
                    ("expected_from_world_id", text(expected_from_world_id)),
                    ("target_world_id", text(target_world_id)),
                ]);
                "PLATFORM_USER_WORLD_TRANSFER"
            }
            OptionalAction::SexChange { requested_sex } => {
                fields.push(("requested_sex", service_sex(requested_sex)));
                "PLATFORM_USER_SEX_CHANGE"
            }
        };
        Ok((variant, fields))
    }
}

/// Publish an already-bound optional operation in the shared rev 2 outbox.
pub(crate) async fn enqueue_optional_in(
    tx: &mut Transaction<'_, Postgres>,
    operation: Uuid,
    request: Uuid,
    expires_at: u64,
    intent: &Intent<OptionalAction>,
    capabilities: OptionalCapabilities,
) -> Result<(), Error> {
    let issued_at_source = issue_time(tx).await?;
    let issuer_decision_id = Uuid::now_v7();
    let key = format!("character-placement:{}:{request}", intent.account_id);
    let (_, binding) = intent.optional_binding()?;
    let source_revision = insert_intent_in(
        tx,
        operation,
        issuer_decision_id,
        &key,
        intent.action.command().command(),
        intent.account_id,
        encode(&object(binding))?,
    )
    .await?;
    let raw = intent.encode(
        capabilities,
        IntentEnvelope {
            issuer_decision_id,
            source_revision,
            operation_id: operation,
            issued_at_source,
            expires_at_source: expires_at,
        },
    )?;
    save_intent_in(tx, operation, &raw).await
}

fn encode_intent(
    command: &str,
    variant: &str,
    envelope: IntentEnvelope,
    binding: Vec<(&str, Value)>,
) -> Result<String, Error> {
    let mut fields = vec![
        ("contract_version", Value::Unsigned(2)),
        ("command", text(command)),
        ("variant", text(variant)),
        ("issuer_authority", text(ISSUER)),
        ("issuer_decision_id", text(envelope.issuer_decision_id)),
        ("source_revision", text(envelope.source_revision)),
        ("operation_id", text(envelope.operation_id)),
    ];
    fields.extend(binding);
    fields.extend([
        ("issued_at_source", text(envelope.issued_at_source)),
        ("expires_at_source", text(envelope.expires_at_source)),
        ("audience", text("OTERYN_GAME_CHARACTER_AUTHORITY")),
    ]);
    encode(&object(fields))
}

/// Receipts hold the validated canonical envelope, including generation and decision time.
/// Pending means the caller had no receipt bytes for the operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionalReceipt {
    Committed(Value),
    Refused { code: String, receipt: Value },
    Conflict(Value),
    Pending,
}
impl OptionalReceipt {
    pub fn decode(
        capabilities: OptionalCapabilities,
        command: OptionalCommand,
        raw: Option<&[u8]>,
    ) -> Result<Self, Error> {
        if !capabilities.permits(command) {
            return Err(Error::Unavailable);
        }
        let Some(raw) = raw else {
            return Ok(Self::Pending);
        };
        let receipt = parse(raw, "PublishCharacterCommandReceiptV2", 1024)?;
        if get(&receipt, "command")? != command.command() {
            return Err(Error::BadInput);
        }
        validate_receipt(&receipt, command.command())?;
        Ok(match get(&receipt, "result_code")? {
            "CHAR_CMD_OK" => Self::Committed(receipt),
            "CHAR_CMD_OPERATION_CONFLICT" => Self::Conflict(receipt),
            code => Self::Refused {
                code: code.into(),
                receipt,
            },
        })
    }
}

pub fn parse(raw: &[u8], operation: &str, max: usize) -> Result<Value, Error> {
    let v = decode(raw, max)?;
    if v.get("contract_version") != Some(&Value::Unsigned(2)) || get(&v, "operation")? != operation
    {
        return Err(Error::BadInput);
    }
    authority(get(&v, "source_authority")?)?;
    Ok(v)
}
pub fn receipt(raw: &[u8]) -> Result<Value, Error> {
    let v = parse(raw, "PublishCharacterCommandReceiptV2", 1024)?;
    let cmd = get(&v, "command")?;
    if !matches!(cmd, SCHEDULE | CANCEL | RENAME) {
        return Err(Error::BadInput);
    }
    validate_receipt(&v, cmd)?;
    Ok(v)
}

fn validate_receipt(v: &Value, cmd: &str) -> Result<(), Error> {
    uuid(get(v, "operation_id")?)?;
    let mut keys = vec![
        "contract_version",
        "operation",
        "source_authority",
        "command",
        "operation_id",
        "outcome",
        "result_code",
    ];
    if get(v, "outcome")? == "COMMITTED" && get(v, "result_code")? == "CHAR_CMD_OK" {
        keys.extend([
            "character_id",
            "account_id",
            "character_revision",
            "projection_epoch",
            "projection_revision",
        ]);
        for k in ["character_id", "account_id"] {
            uuid(get(v, k)?)?;
        }
        for k in [
            "character_revision",
            "projection_epoch",
            "projection_revision",
        ] {
            counter(get(v, k)?, false)?;
        }
        match cmd {
            SCHEDULE => {
                keys.extend([
                    "lifecycle",
                    "deletion_operation_id",
                    "deletion_scheduled_at",
                    "deletion_effective_at",
                ]);
                if get(v, "lifecycle")? != "DELETION_PENDING"
                    || get(v, "deletion_operation_id")? != get(v, "operation_id")?
                {
                    return Err(Error::BadInput);
                }
                if counter(get(v, "deletion_effective_at")?, false)?
                    <= counter(get(v, "deletion_scheduled_at")?, false)?
                {
                    return Err(Error::BadInput);
                }
            }
            CANCEL => {
                keys.extend(["lifecycle", "deletion_operation_id"]);
                uuid(get(v, "deletion_operation_id")?)?;
                if get(v, "lifecycle")? != "ACTIVE" {
                    return Err(Error::BadInput);
                }
            }
            RENAME => {
                keys.extend(["previous_name", "name"]);
                for k in ["previous_name", "name"] {
                    display_name(get(v, k)?)?;
                }
            }
            WORLD_TRANSFER => {
                keys.extend(["from_world_id", "world_id"]);
                if uuid(get(v, "from_world_id")?)? == uuid(get(v, "world_id")?)? {
                    return Err(Error::BadInput);
                }
            }
            SEX_CHANGE => {
                keys.extend(["previous_sex", "sex"]);
                if parse_service_sex(v, "previous_sex")? == parse_service_sex(v, "sex")? {
                    return Err(Error::BadInput);
                }
            }
            _ => return Err(Error::BadInput),
        }
    } else if get(v, "outcome")? != "REJECTED" || !refusal(cmd, get(v, "result_code")?) {
        return Err(Error::BadInput);
    }
    keys.extend(["recovery_generation", "decided_at"]);
    exact(v, &keys)?;
    counter(get(v, "recovery_generation")?, false)?;
    counter(get(v, "decided_at")?, false)?;
    Ok(())
}
fn refusal(cmd: &str, code: &str) -> bool {
    match code {
        "CHAR_CMD_INTENT_INVALID"
        | "CHAR_CMD_INTENT_EXPIRED"
        | "CHAR_CMD_UNSUPPORTED"
        | "CHAR_CMD_OPERATION_CONFLICT"
        | "CHAR_CMD_ACCOUNT_NOT_ELIGIBLE"
        | "CHAR_CMD_CHARACTER_NOT_FOUND"
        | "CHAR_CMD_OWNER_MISMATCH"
        | "CHAR_CMD_CHARACTER_IN_SESSION"
        | "CHAR_CMD_STALE_PRECONDITION"
        | "CHAR_CMD_LIFECYCLE_CONFLICT" => true,
        "CHAR_CMD_DELETION_WINDOW_CLOSED" => cmd == CANCEL,
        "CHAR_CMD_NAME_INVALID" | "CHAR_CMD_NAME_UNAVAILABLE" => cmd == RENAME,
        "CHAR_CMD_SEX_CHANGE_NOT_ALLOWED" => cmd == SEX_CHANGE,
        "CHAR_CMD_WORLD_NOT_ACCEPTED"
        | "CHAR_CMD_CHARACTER_NOT_TRANSFERABLE"
        | "CHAR_CMD_HOUSING_NOT_PREPARED" => cmd == WORLD_TRANSFER,
        _ => false,
    }
}
pub fn display_name(s: &str) -> Result<(), Error> {
    use unicode_normalization::UnicodeNormalization;
    use unicode_properties::UnicodeGeneralCategory;
    if s.is_empty()
        || s.len() > 64
        || s.nfc().collect::<String>() != s
        || s.chars().any(|c| {
            matches!(
                c.general_category(),
                unicode_properties::GeneralCategory::Control
                    | unicode_properties::GeneralCategory::Format
            ) || matches!(c, '"' | '\\')
        })
    {
        return Err(Error::BadInput);
    }
    Ok(())
}
/// Validate echoes against the immutable intent before any financial effect.
pub fn validate_binding(v: &Value, raw: &str) -> Result<(), Error> {
    let intent = decode(raw.as_bytes(), 4096)?;
    if intent.get("contract_version") != Some(&Value::Unsigned(2)) {
        return Err(Error::Conflict);
    }
    let command = get(v, "command")?;
    if command != get(&intent, "command")?
        || (matches!(command, RENAME | WORLD_TRANSFER | SEX_CHANGE)
            && get(v, "operation_id")? != get(&intent, "operation_id")?)
    {
        return Err(Error::BadInput);
    }
    if get(v, "outcome")? == "COMMITTED" {
        for k in ["account_id", "character_id"] {
            if get(v, k)? != get(&intent, k)? {
                return Err(Error::BadInput);
            }
        }
        if counter(get(v, "character_revision")?, false)?
            <= counter(get(&intent, "expected_character_revision")?, false)?
        {
            return Err(Error::BadInput);
        }
        let echoes_match = match command {
            CANCEL => get(v, "deletion_operation_id")? == get(&intent, "deletion_operation_id")?,
            RENAME => get(v, "name")? == get(&intent, "requested_name")?,
            WORLD_TRANSFER => {
                get(v, "from_world_id")? == get(&intent, "expected_from_world_id")?
                    && get(v, "world_id")? == get(&intent, "target_world_id")?
            }
            SEX_CHANGE => {
                parse_service_sex(v, "sex")? == parse_service_sex(&intent, "requested_sex")?
            }
            _ => true,
        };
        if !echoes_match {
            return Err(Error::BadInput);
        }
    }
    Ok(())
}

pub use super::wire::{
    service_counter as number, service_decode as decode_value, service_encode as encode_value,
    service_exact as exact_fields, service_get as string, service_uuid as identifier,
};

#[cfg(test)]
#[path = "world_transfer_wire_tests.rs"]
mod world_transfer_wire_tests;

#[cfg(test)]
mod rename_wire_tests {
    use super::*;

    #[test]
    fn game_rename_v1_vectors_round_trip_and_bind_receipts() -> Result<(), Error> {
        let raw = include_str!("fixtures-rename-v1/rename-intent-response.json");
        let intent = decode(raw.as_bytes(), 4096)?;
        let request = Intent {
            account_id: uuid(get(&intent, "account_id")?)?,
            character_id: uuid(get(&intent, "character_id")?)?,
            expected_character_revision: counter(
                get(&intent, "expected_character_revision")?,
                false,
            )?,
            action: Action::Rename {
                requested_name: get(&intent, "requested_name")?.into(),
            },
        };
        let encoded = encode_intent(
            request.action.command(),
            request.action.variant(),
            IntentEnvelope {
                operation_id: uuid(get(&intent, "operation_id")?)?,
                issuer_decision_id: uuid(get(&intent, "issuer_decision_id")?)?,
                source_revision: counter(get(&intent, "source_revision")?, false)?,
                issued_at_source: counter(get(&intent, "issued_at_source")?, false)?,
                expires_at_source: counter(get(&intent, "expires_at_source")?, false)?,
            },
            request.binding()?,
        )?;
        assert_eq!(encoded.as_bytes(), raw.as_bytes());

        for bytes in [
            include_str!("fixtures-rename-v1/rename-receipt.json"),
            include_str!("fixtures-rename-v1/rename-expired-receipt.json"),
            include_str!("fixtures-rename-v1/rename-name-unavailable-receipt.json"),
            include_str!("fixtures-rename-v1/rename-pending-store-receipt.json"),
        ] {
            let result = receipt(bytes.as_bytes())?;
            assert_eq!(encode(&result)?.as_bytes(), bytes.as_bytes());
            validate_binding(&result, raw)?;
        }
        let committed = include_str!("fixtures-rename-v1/rename-receipt.json");
        let changed = include_str!("fixtures-rename-v1/rename-changed-intent-response.json");
        assert!(validate_binding(&receipt(committed.as_bytes())?, changed).is_err());
        let unrelated = raw.replace(
            get(&intent, "operation_id")?,
            "0192a000-0000-7000-8000-000000000007",
        );
        assert!(validate_binding(&receipt(committed.as_bytes())?, &unrelated).is_err());
        for raw in [
            include_str!("fixtures-rename-v1/rename-read-request.json"),
            include_str!("fixtures-rename-v1/receipt-ack-response.json"),
            changed,
        ] {
            assert_eq!(
                encode(&decode(raw.as_bytes(), 4096)?)?.as_bytes(),
                raw.as_bytes()
            );
        }
        Ok(())
    }
}
