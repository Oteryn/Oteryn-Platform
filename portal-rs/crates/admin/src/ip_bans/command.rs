//! One IP ban command: Part A section 3.2 with `command_version` 2, the `IP_BAN`
//! profile and `source_address` in place of the account and character.
use super::{Error, address::Address};
use oteryn_internal_api::canonical::{self, Shape, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const PROFILE: &str = "IP_BAN";
const MAX_COMMAND: usize = 1024;

static SHAPE: Shape = Shape::Object(&[
    ("operation_id", Shape::Scalar),
    ("sanction_stream_id", Shape::Scalar),
    ("command_version", Shape::Scalar),
    ("intent", Shape::Scalar),
    ("profile", Shape::Scalar),
    ("decision_revision", Shape::Scalar),
    ("prior_decision_revision", Shape::Scalar),
    ("policy_revision", Shape::Scalar),
    ("source_address", Shape::Scalar),
    ("effective_at_ms", Shape::Scalar),
    ("expires_at_ms", Shape::Scalar),
    ("reason_code", Shape::Scalar),
    ("decided_at_ms", Shape::Scalar),
    ("audit_ref", Shape::Scalar),
    ("correlation_id", Shape::Scalar),
]);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    Apply,
    Replace,
    Revoke,
    Expire,
}
impl Intent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Apply => "APPLY",
            Self::Replace => "REPLACE",
            Self::Revoke => "REVOKE",
            Self::Expire => "EXPIRE",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        [Self::Apply, Self::Replace, Self::Revoke, Self::Expire]
            .into_iter()
            .find(|intent| intent.as_str() == value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub operation_id: Uuid,
    pub sanction_stream_id: Uuid,
    pub intent: Intent,
    pub decision_revision: i64,
    pub prior_decision_revision: Option<i64>,
    pub policy_revision: i64,
    pub source_address: Address,
    pub effective_at_ms: Option<i64>,
    pub expires_at_ms: Option<i64>,
    pub reason_code: Option<u16>,
    pub decided_at_ms: i64,
    pub audit_ref: Uuid,
    pub correlation_id: Uuid,
}

impl Command {
    fn valid(&self) -> bool {
        let ids = [
            self.operation_id,
            self.sanction_stream_id,
            self.audit_ref,
            self.correlation_id,
        ];
        let timed = matches!(
            (self.effective_at_ms, self.expires_at_ms),
            (Some(start), Some(end)) if start >= 1 && end > start
        );
        let untimed = self.effective_at_ms.is_none() && self.expires_at_ms.is_none();
        let newer = self
            .prior_decision_revision
            .is_some_and(|prior| prior >= 1 && self.decision_revision > prior);
        let first = self.prior_decision_revision.is_none();
        ids.iter().all(|id| id.get_version_num() == 7)
            && self.decision_revision >= 1
            && self.policy_revision >= 1
            && self.decided_at_ms >= 1
            && self.reason_code != Some(0)
            && match self.intent {
                Intent::Apply => first && timed && self.reason_code.is_some(),
                Intent::Replace => newer && timed && self.reason_code.is_some(),
                Intent::Revoke => newer && untimed && self.reason_code.is_some(),
                Intent::Expire => first && untimed && self.reason_code.is_none(),
            }
    }

    /// The exact canonical bytes A1 and A2 serve.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        if !self.valid() {
            return Err(Error::Unavailable);
        }
        let text = |value: &dyn std::fmt::Display| Value::String(value.to_string());
        let optional = |n: Option<i64>| n.map_or(Value::Null, Value::Signed);
        let members = vec![
            ("operation_id", text(&self.operation_id)),
            ("sanction_stream_id", text(&self.sanction_stream_id)),
            ("command_version", Value::Signed(2)),
            ("intent", text(&self.intent.as_str())),
            ("profile", text(&PROFILE)),
            ("decision_revision", Value::Signed(self.decision_revision)),
            (
                "prior_decision_revision",
                optional(self.prior_decision_revision),
            ),
            ("policy_revision", Value::Signed(self.policy_revision)),
            ("source_address", text(&self.source_address.as_str())),
            ("effective_at_ms", optional(self.effective_at_ms)),
            ("expires_at_ms", optional(self.expires_at_ms)),
            ("reason_code", optional(self.reason_code.map(i64::from))),
            ("decided_at_ms", Value::Signed(self.decided_at_ms)),
            ("audit_ref", text(&self.audit_ref)),
            ("correlation_id", text(&self.correlation_id)),
        ];
        let value = Value::Object(members.into_iter().map(|(k, v)| (k.into(), v)).collect());
        canonical::encode_canonical(&value, MAX_COMMAND, 4, &SHAPE).map_err(|_| Error::Unavailable)
    }
}

/// Lowercase SHA-256 hex of the canonical bytes.
pub fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
