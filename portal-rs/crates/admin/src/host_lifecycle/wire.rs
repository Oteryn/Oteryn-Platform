//! Closed ADM-03 wire types for the verbs this Platform slice sends (`status`,
//! `start`, `stop`, `restart`) and the receipts it accepts. Every other verb
//! fails to decode.
//! Signed bytes are RFC 8785 JCS of the document without its top-level
//! `signature`, verified with strict Ed25519.
use crate::control::canonical;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const CONTRACT: &str = "oteryn.admin-host-lifecycle.v1";
pub const MAX_FRAME: usize = 65_536;
pub const MAX_NUMBER: u64 = 9_007_199_254_740_991;
pub const MAX_TTL_SECONDS: u64 = 120;
/// How old a requester's step-up may be when an R4 command starts to be valid.
const STEP_UP_SECONDS: u64 = 300;
/// How old the second administrator's approval may be at the same time.
const APPROVAL_SECONDS: u64 = 1800;
/// The longest lifetime of an impact preview.
pub const PREVIEW_SECONDS: u64 = 120;

/// ASCII alphanumeric, underscore or hyphen; 1 to 128 bytes.
pub fn valid_id(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Printable ASCII; 1 to 512 bytes.
pub fn valid_reason(value: &str) -> bool {
    (1..=512).contains(&value.len()) && value.bytes().all(|b| (32..=126).contains(&b))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Empty {}

/// A SHA-256 digest; on the wire exactly 64 lowercase hex characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct HostHash([u8; 32]);
impl HostHash {
    pub fn parse(value: &str) -> Option<Self> {
        if value.bytes().any(|b| b.is_ascii_uppercase()) {
            return None;
        }
        <[u8; 32]>::try_from(hex::decode(value).ok()?)
            .ok()
            .map(Self)
    }
}
impl std::fmt::Display for HostHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}
impl From<HostHash> for String {
    fn from(hash: HostHash) -> Self {
        hash.to_string()
    }
}
impl TryFrom<String> for HostHash {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value).ok_or("not a lowercase SHA-256 digest")
    }
}

/// The digest of the game's drain and save receipt a transition relies on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transition {
    pub drain_receipt: HostHash,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "verb",
    content = "arguments",
    rename_all = "kebab-case",
    deny_unknown_fields
)]
pub enum Action {
    Status(Empty),
    Start(Empty),
    Stop(Transition),
    Restart(Transition),
}
impl Action {
    pub fn verb(self) -> &'static str {
        match self {
            Self::Status(_) => "status",
            Self::Start(_) => "start",
            Self::Stop(_) => "stop",
            Self::Restart(_) => "restart",
        }
    }
    /// Present exactly on `stop` and `restart`, which are always R4.
    pub fn drain_receipt(self) -> Option<HostHash> {
        match self {
            Self::Status(_) | Self::Start(_) => None,
            Self::Stop(arguments) | Self::Restart(arguments) => Some(arguments.drain_receipt),
        }
    }
    /// The action a stored verb and argument name.
    pub fn stored(verb: &str, drain_receipt: Option<HostHash>) -> Option<Self> {
        match (verb, drain_receipt) {
            ("stop", Some(drain_receipt)) => Some(Self::Stop(Transition { drain_receipt })),
            ("restart", Some(drain_receipt)) => Some(Self::Restart(Transition { drain_receipt })),
            (verb, None) => Self::parse(verb),
            _ => None,
        }
    }
    /// The verbs that take no argument.
    pub fn parse(verb: &str) -> Option<Self> {
        match verb {
            "status" => Some(Self::Status(Empty {})),
            "start" => Some(Self::Start(Empty {})),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Environment {
    Test,
    Production,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    pub admin_id: String,
    pub approval_id: String,
    pub approved_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Controls {
    pub requester: String,
    pub reason: String,
    pub step_up_at: Option<u64>,
    pub approvals: Vec<Approval>,
    pub preview_digest: Option<HostHash>,
    pub target_confirmation: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub contract: String,
    pub command_id: String,
    pub host_id: String,
    pub node_id: String,
    pub action: Action,
    /// Delegated transitions are not issued here; only `null` is representable.
    pub delegation: (),
    pub environment: Environment,
    pub seq: u64,
    pub not_before: u64,
    pub expires_at: u64,
    pub dry_run: bool,
    pub controls: Controls,
    pub signer_key_id: String,
    pub signature: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReceiptStatus {
    Accepted,
    InProgress,
    Succeeded,
    Failed,
    Rejected,
    Cancelled,
}
impl ReceiptStatus {
    pub fn is_final(self) -> bool {
        !matches!(self, Self::Accepted | Self::InProgress)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::InProgress => "in-progress",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Rejected => "rejected",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostState {
    Stopped,
    Running,
    Reconciling,
    Unknown,
}
impl HostState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Running => "running",
            Self::Reconciling => "reconciling",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SafePoint {
    BeforeEffect,
    AfterDrain,
    AfterSave,
    AfterSwitch,
    Reconciled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostError {
    InvalidFrame,
    InvalidParams,
    PeerDenied,
    SignerUntrusted,
    BadSignature,
    WrongTarget,
    Expired,
    TtlExceeded,
    Replay,
    OutOfOrder,
    IdempotencyConflict,
    ControlMissing,
    PreviewStale,
    ReleaseUntrusted,
    UnsafeRollback,
    DelegationMissing,
    DelegationTargetMismatch,
    DelegationVerbMismatch,
    DelegationExpired,
    DelegationConsumed,
    PreconditionFailed,
    Busy,
    TargetUnavailable,
    Internal,
}
impl HostError {
    /// Game answers these without a receipt; the same command may be sent again.
    pub fn is_retryable(self) -> bool {
        matches!(self, Self::Busy | Self::TargetUnavailable | Self::Internal)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidFrame => "invalid-frame",
            Self::InvalidParams => "invalid-params",
            Self::PeerDenied => "peer-denied",
            Self::SignerUntrusted => "signer-untrusted",
            Self::BadSignature => "bad-signature",
            Self::WrongTarget => "wrong-target",
            Self::Expired => "expired",
            Self::TtlExceeded => "ttl-exceeded",
            Self::Replay => "replay",
            Self::OutOfOrder => "out-of-order",
            Self::IdempotencyConflict => "idempotency-conflict",
            Self::ControlMissing => "control-missing",
            Self::PreviewStale => "preview-stale",
            Self::ReleaseUntrusted => "release-untrusted",
            Self::UnsafeRollback => "unsafe-rollback",
            Self::DelegationMissing => "delegation-missing",
            Self::DelegationTargetMismatch => "delegation-target-mismatch",
            Self::DelegationVerbMismatch => "delegation-verb-mismatch",
            Self::DelegationExpired => "delegation-expired",
            Self::DelegationConsumed => "delegation-consumed",
            Self::PreconditionFailed => "precondition-failed",
            Self::Busy => "busy",
            Self::TargetUnavailable => "target-unavailable",
            Self::Internal => "internal",
        }
    }
}

/// What a dry run found: the exact action, its target and what it would affect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Impact {
    pub command_id: String,
    pub host_id: String,
    pub node_id: String,
    pub action: Action,
    pub delegation: (),
    pub environment: Environment,
    pub expected_revision: HostHash,
    pub affected_world_id: Option<String>,
    pub active_sessions: u64,
    pub expires_at: u64,
    pub digest: HostHash,
}
impl Impact {
    /// SHA-256 of the canonical impact without its `digest`.
    pub fn calculated_digest(&self) -> Option<HostHash> {
        let mut value = serde_json::to_value(self).ok()?;
        value.as_object_mut()?.remove("digest");
        let bytes = canonical::encode_wire(&value).ok()?;
        Some(HostHash(Sha256::digest(bytes).into()))
    }

    fn is_bounded(&self) -> bool {
        [&self.command_id, &self.host_id, &self.node_id]
            .into_iter()
            .chain(&self.affected_world_id)
            .all(|id| valid_id(id))
            && self.active_sessions <= MAX_NUMBER
            && self.expires_at <= MAX_NUMBER
            && self.calculated_digest() == Some(self.digest)
    }

    /// Whether this is the preview `receipt` may carry for the dry run of `action`.
    pub fn answers(&self, receipt: &Receipt, action: Action, environment: Environment) -> bool {
        self.command_id == receipt.command_id
            && self.host_id == receipt.host_id
            && self.node_id == receipt.node_id
            && self.action == action
            && self.environment == environment
            && self.expires_at <= receipt.recorded_at.saturating_add(PREVIEW_SECONDS)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub contract: String,
    pub command_id: String,
    pub host_id: String,
    pub node_id: String,
    pub seq: u64,
    pub request_digest: String,
    pub status: ReceiptStatus,
    pub state: HostState,
    pub safe_point: SafePoint,
    pub error: Option<HostError>,
    pub audit_id: String,
    /// Only a dry run that succeeded reports its impact.
    pub impact: Option<Impact>,
    /// The host's consumed sequence; on every rejected receipt and on no other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_consumed_seq: Option<u64>,
    pub recorded_at: u64,
    pub signer_key_id: String,
    pub signature: String,
}

impl Receipt {
    /// A rejected receipt says that nothing ran and names the last sequence the
    /// host consumed. No other receipt carries that number.
    fn is_consistent(&self) -> bool {
        if self
            .impact
            .as_ref()
            .is_some_and(|impact| self.status != ReceiptStatus::Succeeded || !impact.is_bounded())
        {
            return false;
        }
        match (self.status, self.last_consumed_seq) {
            (ReceiptStatus::Rejected, Some(last)) => {
                last <= MAX_NUMBER
                    && self.state == HostState::Unknown
                    && self.safe_point == SafePoint::BeforeEffect
                    && match self.error {
                        None => false,
                        Some(HostError::Replay) => self.seq <= last,
                        Some(HostError::OutOfOrder) => self.seq > last + 1,
                        Some(error) => !error.is_retryable(),
                    }
            }
            (ReceiptStatus::Rejected, None) | (_, Some(_)) => false,
            (_, None) => true,
        }
    }
}

/// A direct operator command carries no delegation, approval, preview or dry
/// run, and `start` names the node and its step-up. A requester can therefore
/// never appear as the approver of their own command.
pub fn is_direct(envelope: &Envelope) -> bool {
    let controls = &envelope.controls;
    !envelope.dry_run
        && controls.approvals.is_empty()
        && controls.preview_digest.is_none()
        && match envelope.action {
            Action::Status(_) => true,
            Action::Start(_) => {
                controls
                    .step_up_at
                    .is_some_and(|at| at <= envelope.not_before)
                    && controls.target_confirmation.as_deref() == Some(envelope.node_id.as_str())
            }
            Action::Stop(_) | Action::Restart(_) => false,
        }
}

/// Whether the envelope carries every control its action needs. `stop` and
/// `restart` always need a fresh step-up. A real run also names one approval by
/// another administrator, the preview and the node; a dry run names none of them.
pub fn is_controlled(envelope: &Envelope) -> bool {
    let controls = &envelope.controls;
    let recent = |at: u64, limit: u64| {
        envelope
            .not_before
            .checked_sub(at)
            .is_some_and(|age| age <= limit)
    };
    match envelope.action {
        Action::Status(_) | Action::Start(_) => is_direct(envelope),
        Action::Stop(_) | Action::Restart(_) => {
            controls
                .step_up_at
                .is_some_and(|at| recent(at, STEP_UP_SECONDS))
                && if envelope.dry_run {
                    controls.approvals.is_empty()
                        && controls.preview_digest.is_none()
                        && controls.target_confirmation.is_none()
                } else {
                    matches!(controls.approvals.as_slice(), [approval]
                        if approval.admin_id != controls.requester
                            && recent(approval.approved_at, APPROVAL_SECONDS))
                        && controls.preview_digest.is_some()
                        && controls.target_confirmation.as_deref()
                            == Some(envelope.node_id.as_str())
                }
        }
    }
}

/// RFC 8785 bytes of the document without its top-level `signature`.
pub fn signed_bytes<T: Serialize>(document: &T) -> Result<Vec<u8>, serde_json::Error> {
    let mut value = serde_json::to_value(document)?;
    if let Some(object) = value.as_object_mut() {
        object.remove("signature");
    }
    canonical::encode_wire(&value)
}

/// Lowercase hex SHA-256 of the signed bytes; a receipt's `request_digest`.
pub fn request_digest(envelope: &Envelope) -> Result<String, serde_json::Error> {
    Ok(hex::encode(Sha256::digest(signed_bytes(envelope)?)))
}

pub fn sign(envelope: &mut Envelope, key: &SigningKey) -> Result<(), serde_json::Error> {
    let signature = key.sign(&signed_bytes(envelope)?);
    envelope.signature = URL_SAFE_NO_PAD.encode(signature.to_bytes());
    Ok(())
}

pub fn signature_valid<T: Serialize>(document: &T, signature: &str, key: &VerifyingKey) -> bool {
    if signature.len() != 86 {
        return false;
    }
    let Ok(raw) = URL_SAFE_NO_PAD.decode(signature) else {
        return false;
    };
    let (Ok(signature), Ok(bytes)) = (Signature::from_slice(&raw), signed_bytes(document)) else {
        return false;
    };
    key.verify_strict(&bytes, &signature).is_ok()
}

/// Closed, duplicate-rejecting receipt decoding. The signature is not checked.
pub fn decode_receipt(bytes: &[u8]) -> Option<(Receipt, Value)> {
    if bytes.is_empty() || bytes.len() > MAX_FRAME {
        return None;
    }
    let canonical::Json(value) = serde_json::from_slice(bytes).ok()?;
    let receipt: Receipt = serde_json::from_value(value.clone()).ok()?;
    // An omitted nullable member or a coerced number would change the signed object.
    if serde_json::to_value(&receipt).ok()? != value {
        return None;
    }
    let bounded = receipt.contract == CONTRACT
        && [
            &receipt.command_id,
            &receipt.host_id,
            &receipt.node_id,
            &receipt.audit_id,
            &receipt.signer_key_id,
        ]
        .into_iter()
        .all(|id| valid_id(id))
        && receipt.seq <= MAX_NUMBER
        && receipt.recorded_at <= MAX_NUMBER
        && receipt.is_consistent();
    bounded.then_some((receipt, value))
}
