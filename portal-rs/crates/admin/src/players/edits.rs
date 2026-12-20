use crate::{
    rbac::Permission,
    staff_actions::{AuditChange, Error},
};
use oteryn_identity::{
    accounts::{address_available, normalize_email},
    email_change::{readiness, text},
    reset::valid_email,
    verify::token_hash,
};
use sqlx::PgConnection;
use uuid::Uuid;

#[derive(Debug, Clone, Default)]
pub(super) struct Settings {
    pub status: bool,
    pub email_origin: Option<String>,
}

impl Settings {
    pub fn configured(
        lookup: &dyn Fn(&str) -> Option<String>,
        delivery_origin: impl FnOnce() -> Option<String>,
    ) -> Self {
        let security_edits =
            lookup("OTERYN_ADMIN_ACCOUNT_SECURITY_EDITS_ENABLED").as_deref() == Some("true");
        // The worker compares the origin stored with the notice verbatim.
        let email_origin = security_edits
            .then(delivery_origin)
            .flatten()
            .filter(|origin| {
                lookup("OTERYN_ADMIN_ACCOUNT_EMAIL_WORKER_ORIGIN")
                    .is_none_or(|worker_origin| worker_origin == *origin)
            });
        Self {
            status: security_edits,
            email_origin,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Field {
    Note,
    Flag,
    Status,
    Email,
}

impl Field {
    pub fn parse(action: &str) -> Option<Self> {
        match action {
            "note" => Some(Self::Note),
            "review-flag" => Some(Self::Flag),
            "account-status" => Some(Self::Status),
            "account-email" => Some(Self::Email),
            _ => None,
        }
    }

    pub fn permission(self) -> Permission {
        match self {
            Self::Note => Permission::ManageSupportTickets,
            Self::Flag => Permission::EditAccountFlags,
            Self::Status => Permission::EditAccountStatus,
            Self::Email => Permission::EditAccountEmail,
        }
    }

    pub fn validate(
        self,
        value: &str,
        settings: &Settings,
        submission: Option<Uuid>,
    ) -> Result<Edit, Error> {
        match (self, value.trim()) {
            (Self::Note, note) => {
                let note = oteryn_web::normalize_textarea(note);
                super::valid_text(&note, 4000).map_err(|_| Error::Invalid)?;
                let submission = submission.filter(|id| !id.is_nil()).ok_or(Error::Invalid)?;
                Ok(Edit::Note {
                    submission,
                    body: note,
                })
            }
            (Self::Flag, "yes") => Ok(Edit::Flag(true)),
            (Self::Flag, "no") => Ok(Edit::Flag(false)),
            (Self::Status, _) if !settings.status => Err(Error::Forbidden),
            (Self::Status, "active") => Ok(Edit::Status("active")),
            (Self::Status, "suspended") => Ok(Edit::Status("suspended")),
            (Self::Email, address) => {
                let origin = settings.email_origin.clone().ok_or(Error::Forbidden)?;
                let submission = submission.filter(|id| !id.is_nil()).ok_or(Error::Invalid)?;
                if !valid_email(address) {
                    return Err(Error::Invalid);
                }
                Ok(Edit::Email {
                    submission,
                    address: normalize_email(address),
                    origin,
                })
            }
            _ => Err(Error::Invalid),
        }
    }
}

pub(super) enum Edit {
    Note {
        submission: Uuid,
        body: String,
    },
    Flag(bool),
    Status(&'static str),
    Email {
        submission: Uuid,
        address: String,
        origin: String,
    },
}

impl Edit {
    pub async fn apply(
        self,
        db: &mut PgConnection,
        actor: Uuid,
        target: Uuid,
    ) -> Result<Option<AuditChange>, Error> {
        let (status, verified, protected) =
            target_state(db, target).await?.ok_or(Error::Invalid)?;

        let change = match self {
            Self::Note { submission, body } => {
                let inserted = sqlx::query(
                    "INSERT INTO player_notes(id,account_id,author,body) VALUES($1,$2,$3,$4)
                     ON CONFLICT (id) DO NOTHING",
                )
                .bind(submission)
                .bind(target)
                .bind(actor)
                .bind(&body)
                .execute(&mut *db)
                .await?
                .rows_affected();
                if inserted == 0 {
                    let retry: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM player_notes
                         WHERE id=$1 AND account_id=$2 AND author=$3 AND body=$4)",
                    )
                    .bind(submission)
                    .bind(target)
                    .bind(actor)
                    .bind(&body)
                    .fetch_one(db)
                    .await?;
                    return if retry {
                        Ok(None)
                    } else {
                        Err(Error::Conflict)
                    };
                }
                AuditChange::AccountNote {
                    account: target,
                    note: submission,
                }
            }
            Self::Flag(enabled) => {
                if protected {
                    return Err(Error::Forbidden);
                }
                let old = needs_review(db, target).await?;
                if old == enabled {
                    return Ok(None);
                }
                sqlx::query(
                    "INSERT INTO staff_account_flags(account_id, needs_review) VALUES($1,$2)
                     ON CONFLICT (account_id) DO UPDATE SET needs_review=excluded.needs_review",
                )
                .bind(target)
                .bind(enabled)
                .execute(&mut *db)
                .await?;
                AuditChange::ReviewFlag {
                    account: target,
                    before: old,
                    after: enabled,
                }
            }
            Self::Status(next) => {
                if protected || actor == target || !verified {
                    return Err(Error::Forbidden);
                }
                let previous = match status.as_str() {
                    "active" => "active",
                    "suspended" => "suspended",
                    _ => return Err(Error::Conflict),
                };
                if previous == next {
                    return Ok(None);
                }
                sqlx::query("UPDATE accounts SET status=$2, updated_at=now() WHERE id=$1")
                    .bind(target)
                    .bind(next)
                    .execute(&mut *db)
                    .await?;
                if next == "suspended" {
                    // The status update advances the native generation via the
                    // existing account trigger. Revoke persisted credentials too.
                    oteryn_identity::recovery_key::revoke_authorizations(db, target).await?;
                }
                sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
                    .bind(target)
                    .execute(&mut *db)
                    .await?;
                AuditChange::AccountStatus {
                    account: target,
                    suspended: next == "suspended",
                }
            }
            Self::Email {
                submission,
                address,
                origin,
            } => {
                if protected
                    || actor == target
                    || !verified
                    || status != "active"
                    || !readiness::agreed(&mut *db, &origin).await?
                {
                    return Err(Error::Forbidden);
                }
                let Some(request) =
                    queue_email_change(db, actor, target, submission, &address, &origin).await?
                else {
                    return Ok(None);
                };
                AuditChange::AccountEmail {
                    account: target,
                    request,
                }
            }
        };
        Ok(Some(change))
    }
}

pub(super) async fn target_state(
    db: &mut PgConnection,
    target: Uuid,
) -> Result<Option<(String, bool, bool)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT status, email_verified_at IS NOT NULL,
            EXISTS (SELECT 1 FROM account_roles WHERE account_id=$1)
            OR EXISTS (SELECT 1 FROM account_terminations WHERE account_id=$1
                       AND cancelled_at IS NULL AND finalized_at IS NULL)
         FROM accounts WHERE id=$1",
    )
    .bind(target)
    .fetch_optional(&mut *db)
    .await
}

pub(super) async fn needs_review(db: &mut PgConnection, target: Uuid) -> Result<bool, sqlx::Error> {
    Ok(
        sqlx::query_scalar("SELECT needs_review FROM staff_account_flags WHERE account_id=$1")
            .bind(target)
            .fetch_optional(db)
            .await?
            .unwrap_or(false),
    )
}

async fn queue_email_change(
    db: &mut PgConnection,
    actor: Uuid,
    target: Uuid,
    submission: Uuid,
    address: &str,
    origin: &str,
) -> Result<Option<Uuid>, Error> {
    // The account lock serializes submissions for this target, including with
    // password reset. A cancelled proposal still owns its submission ID.
    let replay: Option<bool> = sqlx::query_scalar(
        "SELECT account_id=$2 AND staff_submission_actor=$3 AND new_email=$4
         FROM account_email_changes WHERE staff_submission_id=$1",
    )
    .bind(submission)
    .bind(target)
    .bind(actor)
    .bind(address)
    .fetch_optional(&mut *db)
    .await?;
    if let Some(matches) = replay {
        return if matches {
            Ok(None)
        } else {
            Err(Error::Conflict)
        };
    }

    // The staff action already holds the account row. Try the identity address
    // lock without waiting to avoid a lock inversion with the owner flow.
    let claimed: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1,0))")
            .bind(address)
            .fetch_one(&mut *db)
            .await?;
    if !claimed || !address_available(db, Some(target), address).await? {
        return Err(Error::Conflict);
    }
    let (old, locale): (String, String) = sqlx::query_as(
        "SELECT email, locale FROM accounts WHERE id=$1
         AND email_change_blocked_until <= clock_timestamp()
         AND NOT EXISTS (
            SELECT 1 FROM account_email_changes WHERE account_id=$1 AND kind='primary'
            AND cancelled_at IS NULL AND reverted_at IS NULL
            AND ((applied_at IS NULL AND expires_at > clock_timestamp())
                 OR (applied_at IS NOT NULL AND revert_until > clock_timestamp()))
         )",
    )
    .bind(target)
    .fetch_optional(&mut *db)
    .await?
    .ok_or(Error::Conflict)?;
    if normalize_email(&old) == address {
        return Err(Error::Invalid);
    }

    sqlx::query(
        "UPDATE account_email_changes SET cancelled_at=now(), updated_at=now()
         WHERE account_id=$1 AND kind='primary' AND applied_at IS NULL
         AND cancelled_at IS NULL AND reverted_at IS NULL AND expires_at <= clock_timestamp()",
    )
    .bind(target)
    .execute(&mut *db)
    .await?;
    let (confirmation, revert): (String, String) = sqlx::query_as(
        "SELECT replace(gen_random_uuid()::text || gen_random_uuid()::text, '-', ''),
                replace(gen_random_uuid()::text || gen_random_uuid()::text, '-', '')",
    )
    .fetch_one(&mut *db)
    .await?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO account_email_changes
            (account_id, kind, old_email, new_email, confirmation_hash, revert_hash,
             immediate, apply_after, expires_at, revert_until, initiated_by_staff,
             staff_submission_id, staff_submission_actor)
         VALUES ($1, 'primary', $2, $3, $4, $5, false, now()+interval '7 days',
                 now()+interval '8 days', now()+interval '30 days', true, $6, $7)
         RETURNING id",
    )
    .bind(target)
    .bind(&old)
    .bind(address)
    .bind(token_hash(&confirmation))
    .bind(token_hash(&revert))
    .bind(submission)
    .bind(actor)
    .fetch_one(&mut *db)
    .await?;
    let body = format!(
        "{}\n\n{address}\n\n{origin}/{locale}/account/security/email",
        text(&locale, "assisted")?
    );
    sqlx::query(
        "INSERT INTO account_email_change_mail(change_id,recipient,subject,body)
         VALUES($1,$2,$3,$4)",
    )
    .bind(id)
    .bind(&old)
    .bind(text(&locale, "title")?)
    .bind(body)
    .execute(&mut *db)
    .await?;
    Ok(Some(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staff_email_requires_exact_worker_origin_when_configured() {
        let origin = "https://portal.example.test";
        for (worker_origin, available) in [
            (None, true),
            (Some(origin), true),
            (Some("https://localhost:18443"), false),
            (Some("https://portal.example.test:18443"), false),
            (Some("http://portal.example.test"), false),
            (Some(""), false),
        ] {
            let settings = Settings::configured(
                &|key| match key {
                    "OTERYN_ADMIN_ACCOUNT_SECURITY_EDITS_ENABLED" => Some("true".into()),
                    "OTERYN_ADMIN_ACCOUNT_EMAIL_WORKER_ORIGIN" => worker_origin.map(str::to_owned),
                    _ => None,
                },
                || Some(origin.into()),
            );
            assert_eq!(
                settings.email_origin.as_deref(),
                available.then_some(origin)
            );
            assert!(settings.status);
        }
    }

    #[test]
    fn account_edit_validation_is_typed_and_fails_closed() {
        let disabled = Settings::default();
        assert!(matches!(
            Field::Note.validate("first\r\nsecond", &disabled, Some(Uuid::now_v7())),
            Ok(Edit::Note { body, .. }) if body == "first\nsecond"
        ));
        let enabled = Settings {
            status: true,
            email_origin: Some("https://example.test".into()),
        };
        assert!(matches!(
            Field::Status.validate("active", &disabled, None),
            Err(Error::Forbidden)
        ));
        assert!(matches!(
            Field::Email.validate("new@example.test", &disabled, None),
            Err(Error::Forbidden)
        ));
        assert!(matches!(
            Field::Status.validate("closed", &enabled, Some(Uuid::now_v7())),
            Err(Error::Invalid)
        ));
        assert!(matches!(
            Field::Email.validate("invalid", &enabled, Some(Uuid::now_v7())),
            Err(Error::Invalid)
        ));
        for submission in [None, Some(Uuid::nil())] {
            assert!(matches!(
                Field::Email.validate("new@example.test", &enabled, submission),
                Err(Error::Invalid)
            ));
        }
        assert!(matches!(
            Field::Flag.validate("true", &enabled, Some(Uuid::now_v7())),
            Err(Error::Invalid)
        ));
        assert!(matches!(
            Field::Note.validate("  ", &enabled, Some(Uuid::now_v7())),
            Err(Error::Invalid)
        ));
        assert!(matches!(
            Field::Status.validate("suspended", &enabled, Some(Uuid::now_v7())),
            Ok(Edit::Status("suspended"))
        ));
        assert!(
            matches!(Field::Email.validate(" NEW@example.test ", &enabled, Some(Uuid::now_v7())), Ok(Edit::Email { address, .. }) if address == "new@example.test")
        );
        assert!(matches!(
            Field::Flag.validate("yes", &enabled, Some(Uuid::now_v7())),
            Ok(Edit::Flag(true))
        ));
        assert!(
            matches!(Field::Note.validate("  review details  ", &enabled, Some(Uuid::now_v7())), Ok(Edit::Note { body, .. }) if body == "review details")
        );
    }
}
