//! One-minute quotas shared by staff handlers and the inventory.

pub(crate) type MinuteQuota = (&'static str, i64);

pub(crate) const INCIDENT_READ: MinuteQuota = ("incident-read", 60);
pub(crate) const INCIDENT_CHANGE: MinuteQuota = ("incident-change", 30);
pub(crate) const CHARACTER_CASE_WRITE: MinuteQuota = ("staff-character-case-write", 30);
pub(crate) const MAIL_OUTBOX_READ: MinuteQuota = ("mail-outbox-read", 60);
pub(crate) const MAIL_OUTBOX_CHANGE: MinuteQuota = ("mail-outbox-change", 30);
pub(crate) const MAIL_OUTBOX_BATCH: MinuteQuota = ("mail-outbox-batch", 5);
pub(crate) const OPERATIONAL_MAIL_PREVIEW: MinuteQuota = ("operational-mail-preview", 5);
pub(crate) const OPERATIONAL_MAIL_REVIEW: MinuteQuota = ("operational-mail-review", 15);

pub(crate) type RollingQuota = (&'static str, u16);

pub(crate) const PLAYER_SEARCH: RollingQuota = ("staff.players.search", 30);
pub(crate) const PLAYER_CONTACT: RollingQuota = ("staff.players.contact", 6);
