//! Staff invitation issuance and one-time redemption under the RBAC fence.
mod web;
pub use web::router;

use crate::{
    audit::{self, AuditContext, Entry},
    rbac::{self, AccountStateReader, Authorizer, CheckContext, Error, Permission},
};
use oteryn_identity::{
    accounts::normalize_email,
    reset::DeliveryKey,
    verify::{new_token, token_hash},
};
use oteryn_web::session::{CommittedRotation, reissue_in_transaction};
use serde::Deserialize;
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use time::{OffsetDateTime, UtcOffset};
use uuid::Uuid;

pub const MAIL_KIND: &str = "email.staff-invite";
const DELIVERY_ATTEMPT_BUDGET: i32 = 5;
// The outbox schema caps max_attempts at 100.
const DELIVERY_ATTEMPT_LIMIT: i32 = 100;

#[derive(Deserialize)]
struct Delivery {
    invite: Uuid,
    ciphertext: Vec<u8>,
}

fn delivery_token(key: &DeliveryKey, payload: &str) -> Result<(Uuid, String), &'static str> {
    let job: Delivery = serde_json::from_str(payload).map_err(|_| "invalid staff invite job")?;
    let token = key
        .open(&job.ciphertext)
        .ok_or("invalid staff invite ciphertext")?;
    Ok((job.invite, token))
}

pub enum DeliveryDecision {
    Send {
        email: String,
        locale: String,
        token: String,
        expires_at: OffsetDateTime,
    },
    AwaitingApproval,
    AwaitingIssuerAuthority,
    KeyUnavailable,
    Closed,
}

impl std::fmt::Debug for DeliveryDecision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Send { .. } => "Send([redacted])",
            Self::AwaitingApproval => "AwaitingApproval",
            Self::AwaitingIssuerAuthority => "AwaitingIssuerAuthority",
            Self::KeyUnavailable => "KeyUnavailable",
            Self::Closed => "Closed",
        })
    }
}

// Compose only compile-time query fragments. Account IDs and grant permissions
// are still bound separately by the caller.
macro_rules! delegable_role {
    () => {
        "r.key<>'owner' AND (r.key<>'platform_admin' OR r.built_in)"
    };
}

macro_rules! pending_invite {
    () => {
        "i.accepted_at IS NULL AND i.revoked_at IS NULL AND i.expires_at>clock_timestamp()"
    };
}

macro_rules! current_manager {
    ($account_predicate:literal, $required:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM accounts a WHERE ",
            $account_predicate,
            " AND a.status='active' AND a.email_verified_at IS NOT NULL
          AND 3=(SELECT count(DISTINCT rp.permission)
                 FROM account_roles ar JOIN role_permissions rp ON rp.role_id=ar.role_id
                 WHERE ar.account_id=a.id AND rp.permission=ANY(",
            $required,
            "))
          AND NOT EXISTS (
            SELECT 1 FROM unnest(i.role_ids) AS requested(id)
            WHERE NOT EXISTS (
              SELECT 1 FROM account_roles ar JOIN roles r ON r.id=ar.role_id
              WHERE ar.account_id=a.id AND r.id=requested.id AND ",
            delegable_role!(),
            "))
        )"
        )
    };
}

macro_rules! awaiting_approval {
    ($required:literal) => { concat!(
        "((i.requires_approval OR EXISTS (SELECT 1 FROM roles r WHERE r.id=ANY(i.role_ids) AND ",
        rbac::protected_role_sql!(), ")) AND NOT ",
        current_manager!("a.id=i.approved_by AND a.id<>i.invited_by AND lower(a.email)<>i.email", $required), ")"
    ) };
}

/// Recover unspent claims left by an older or interrupted worker. The current
/// credential and live invite must agree before making the job due again.
pub async fn recover_rollback_mail(pool: &PgPool, key: &DeliveryKey) -> Result<u64, sqlx::Error> {
    recover_mail(
        pool,
        concat!(
            "SELECT o.id,o.payload::text,i.token_hash,i.expires_at
             FROM outbox o JOIN staff_invites i ON o.idempotency_key=i.id::text
             WHERE o.kind=$1 AND o.state='dead' AND o.mail_cancelled_at IS NULL
               AND (o.last_error IN ('unknown job kind: email.staff-invite','invalid staff invite ciphertext')
                 OR (o.last_error='lease expired on final attempt'
                     AND o.mail_delivery_attempt IS DISTINCT FROM o.attempts))
               AND o.payload->>'invite'=i.id::text
               AND ($2::uuid IS NULL OR o.id>$2) AND ",
            pending_invite!(),
            " ORDER BY o.id LIMIT 64 FOR UPDATE OF o,i SKIP LOCKED"
        ),
        MAIL_KIND,
        |payload, expected| {
            serde_json::from_str::<Delivery>(payload)
                .ok()
                .and_then(|job| key.open(&job.ciphertext))
                .is_some_and(|token| token_hash(&token) == expected)
        },
    )
    .await
}

pub(crate) async fn recover_mail(
    pool: &PgPool,
    candidates: &'static str,
    kind: &str,
    credential_matches: impl Fn(&str, &[u8]) -> bool,
) -> Result<u64, sqlx::Error> {
    let mut recovered = 0;
    let mut after = None;
    loop {
        let mut tx = pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        let jobs: Vec<(Uuid, String, Vec<u8>, OffsetDateTime)> = sqlx::query_as(candidates)
            .bind(kind)
            .bind(after)
            .fetch_all(&mut *tx)
            .await?;
        let Some(&(last, _, _, _)) = jobs.last() else {
            tx.commit().await?;
            return Ok(recovered);
        };
        after = Some(last);
        let (ids, expiries): (Vec<Uuid>, Vec<OffsetDateTime>) = jobs
            .into_iter()
            .filter(|(_, payload, expected, _)| credential_matches(payload, expected))
            .map(|(id, _, _, expires_at)| (id, expires_at))
            .unzip();
        // Preserve the old claim number and restore at least one usable
        // attempt, including rows previously revived with attempts at the cap.
        recovered += sqlx::query(
            "UPDATE outbox o SET state='pending',run_after=clock_timestamp(),
                 mail_attempts_credited=least(attempts,greatest(mail_attempts_credited+1,attempts-max_attempts+1)),
                 last_error=NULL,updated_at=clock_timestamp()
             FROM unnest($1::uuid[],$2::timestamptz[]) AS valid(id,expires_at)
             WHERE o.id=valid.id AND valid.expires_at>clock_timestamp()",
        )
        .bind(&ids)
        .bind(&expiries)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
    }
}

const DELIVERY_STATUS: &str = concat!(
    "SELECT i.email,i.locale,i.expires_at,i.token_hash,",
    current_manager!("a.id=i.invited_by", "$2"),
    ",",
    awaiting_approval!("$2"),
    " FROM staff_invites i WHERE i.id=$1 AND ",
    pending_invite!()
);

type DeliveryStatus = (String, String, OffsetDateTime, Vec<u8>, bool, bool);

/// Decide from current delegation authority and the exact delivery credential.
pub async fn delivery(
    pool: &PgPool,
    key: &DeliveryKey,
    payload: &str,
) -> Result<DeliveryDecision, &'static str> {
    let job: Delivery = serde_json::from_str(payload).map_err(|_| "invalid staff invite job")?;
    let address: Option<DeliveryStatus> = sqlx::query_as(DELIVERY_STATUS)
        .bind(job.invite)
        .bind(issue_permissions().as_slice())
        .fetch_optional(pool)
        .await
        .map_err(|_| "staff invite delivery unavailable")?;
    let Some((email, locale, expires_at, expected, issuer_current, awaiting_approval)) = address
    else {
        return Ok(DeliveryDecision::Closed);
    };
    let Some(token) = key.open(&job.ciphertext) else {
        return Ok(DeliveryDecision::KeyUnavailable);
    };
    Ok(if token_hash(&token) != expected {
        DeliveryDecision::Closed
    } else if !issuer_current {
        DeliveryDecision::AwaitingIssuerAuthority
    } else if awaiting_approval {
        DeliveryDecision::AwaitingApproval
    } else {
        DeliveryDecision::Send {
            email,
            locale,
            token,
            expires_at,
        }
    })
}

pub fn mail_text(locale: &str, expires_at: OffsetDateTime) -> (String, String) {
    let expiry = expires_at.to_offset(UtcOffset::UTC);
    let date = if locale == "pl" {
        format!(
            "{:02}.{:02}.{:04}",
            expiry.day(),
            u8::from(expiry.month()),
            expiry.year()
        )
    } else {
        expiry.date().to_string()
    };
    let mut args = fluent_bundle::FluentArgs::new();
    args.set(
        "expiry",
        format!(
            "{date} {:02}:{:02}:{:02} UTC",
            expiry.hour(),
            expiry.minute(),
            expiry.second()
        ),
    );
    (
        crate::web::text(locale, "staff-invite-mail-subject"),
        crate::web::text_with_args(locale, "staff-invite-mail-body", Some(&args)),
    )
}

const MANAGE: [Permission; 2] = [Permission::Access, Permission::ManageRoles];
const ISSUE: [Permission; 3] = [MANAGE[0], MANAGE[1], Permission::GrantRoles];

// Membership implies possession of the role's permissions. Require membership
// in each selected role, including an explicit built-in platform_admin grant.
fn delegable_roles_sql() -> &'static str {
    concat!(
        "SELECT r.id,r.key FROM account_roles ar JOIN roles r ON r.id=ar.role_id WHERE ar.account_id=$1 AND ",
        delegable_role!(),
        " ORDER BY r.key"
    )
}

fn issue_permissions() -> [&'static str; 3] {
    ISSUE.map(|permission| permission.as_str())
}

async fn check_roles(tx: &mut PgConnection, actor: Uuid, roles: &[Uuid]) -> Result<(), Error> {
    let held: Vec<(Uuid, String)> = sqlx::query_as(delegable_roles_sql())
        .bind(actor)
        .fetch_all(tx)
        .await?;
    if roles
        .iter()
        .all(|id| held.iter().any(|(held_id, _)| held_id == id))
    {
        Ok(())
    } else {
        Err(Error::Denied)
    }
}

#[derive(sqlx::FromRow)]
struct Pending {
    id: Uuid,
    email: String,
    invited_by: Uuid,
    role_ids: Vec<Uuid>,
    approved_by: Option<Uuid>,
    awaiting_approval: bool,
}

impl Pending {
    async fn by_id(conn: &mut PgConnection, id: Uuid) -> Result<Self, Error> {
        sqlx::query_as(concat!(
            "SELECT i.id,i.email,i.invited_by,i.role_ids,i.approved_by,",
            awaiting_approval!("$2"),
            " AS awaiting_approval FROM staff_invites i WHERE ",
            pending_invite!(),
            " AND i.id=$1"
        ))
        .bind(id)
        .bind(issue_permissions().as_slice())
        .fetch_optional(conn)
        .await?
        .ok_or(Error::Denied)
    }

    // Account locks precede the RBAC fence. A concurrent reapproval can change
    // the set of accounts we needed to lock, so refuse that in-flight request.
    async fn recheck_locked(&self, conn: &mut PgConnection) -> Result<Self, Error> {
        let current = Self::by_id(conn, self.id).await?;
        if current.approved_by != self.approved_by {
            return Err(Error::Denied);
        }
        Ok(current)
    }
}

#[derive(sqlx::FromRow)]
struct Listing {
    id: Uuid,
    email: String,
    roles: Vec<String>,
    awaiting_approval: bool,
    delivery_exhausted: bool,
    retry_attempt: Option<i32>,
}

async fn pending_for(
    pool: &PgPool,
    issuer: Uuid,
    before: Option<Uuid>,
) -> Result<Vec<Listing>, sqlx::Error> {
    sqlx::query_as(concat!(
        "SELECT i.id,i.email,ARRAY(SELECT r.key FROM roles r WHERE r.id=ANY(i.role_ids) ORDER BY r.key) AS roles,
         ", awaiting_approval!("$3"), " AS awaiting_approval,
         o.id IS NOT NULL AS delivery_exhausted,
         CASE WHEN o.attempts-o.mail_attempts_credited<$5 AND ", current_manager!("a.id=i.invited_by", "$3"),
        " THEN o.attempts END AS retry_attempt
         FROM staff_invites i LEFT JOIN outbox o ON o.kind=$4 AND o.idempotency_key=i.id::text
         AND o.state='dead' AND o.mail_cancelled_at IS NULL WHERE ",
        pending_invite!(), " AND i.invited_by=$1 AND ($2::uuid IS NULL OR i.id<$2) ORDER BY i.id DESC LIMIT 51",
    ))
    .bind(issuer)
    .bind(before)
    .bind(issue_permissions().as_slice())
    .bind(MAIL_KIND)
    .bind(DELIVERY_ATTEMPT_LIMIT)
    .fetch_all(pool)
    .await
}

struct Invites<A> {
    pool: PgPool,
    auth: Authorizer<A>,
}

struct InviteRequest<'a> {
    key: Uuid,
    reason: &'a str,
}

fn invite_reason(reason: &str) -> Result<&str, Error> {
    let reason = reason.trim();
    if reason.is_empty() || reason.chars().count() > 500 || reason.chars().any(char::is_control) {
        return Err(Error::InvalidInput);
    }
    Ok(reason)
}

impl<A: AccountStateReader> Invites<A> {
    async fn create(
        &self,
        actor: CheckContext,
        key: &DeliveryKey,
        email: &str,
        mut roles: Vec<Uuid>,
        locale: &str,
        request: InviteRequest<'_>,
    ) -> Result<Uuid, Error> {
        let reason = invite_reason(request.reason)?;
        let request_key = request.key;
        let email = normalize_email(email);
        roles.sort_unstable();
        roles.dedup();
        if request_key.is_nil()
            // The shared verification check also refuses address literals.
            || !oteryn_identity::register::valid_verification_email(&email)
            || !(1..=32).contains(&roles.len())
        {
            return Err(Error::InvalidInput);
        }
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        rbac::authorize_mutation(&mut tx, &[], &self.auth, actor, &ISSUE).await?;
        require_recent_password(&mut tx, actor).await?;
        let proof =
            key.staff_invite_request_proof(actor.account, request_key, &email, &roles, locale)?;
        // The proof follows the retained invitation through recipient redaction.
        // A disposed invitation leaves only its reserved request key, and so does
        // a redacted legacy invitation that was issued before request proofs.
        if let Some((id, matches)) = sqlx::query_as::<_, (Option<Uuid>, Option<bool>)>(
            "SELECT i.id, (i.email=$3 AND i.role_ids=$4 AND i.locale=$5)
                       OR coalesce(i.email='[redacted]' AND i.request_proof=$6, false)
             FROM staff_invite_requests r
             LEFT JOIN staff_invites i
                 ON i.invited_by=r.invited_by AND i.request_key=r.request_key
                AND (i.email<>'[redacted]' OR i.request_proof IS NOT NULL)
             WHERE r.invited_by=$1 AND r.request_key=$2",
        )
        .bind(actor.account)
        .bind(request_key)
        .bind(&email)
        .bind(&roles)
        .bind(locale)
        .bind(proof.as_slice())
        .fetch_optional(&mut *tx)
        .await?
        {
            let Some(id) = id else {
                return Err(Error::Conflict);
            };
            if matches != Some(true) {
                return Err(Error::InvalidInput);
            }
            tx.commit().await?;
            return Ok(id);
        }
        let issuer_email: String = sqlx::query_scalar(
            "SELECT email FROM accounts WHERE id=$1 AND email_verified_at IS NOT NULL",
        )
        .bind(actor.account)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Denied)?;
        if normalize_email(&issuer_email) == email {
            return Err(Error::InvalidInput);
        }
        check_roles(&mut tx, actor.account, &roles).await?;
        let requires_approval = rbac::requires_grant_approval(&mut tx, &roles).await?;
        let token = new_token()?;
        let ciphertext = key.seal(&token)?;
        let id = Uuid::now_v7();
        let (created, expires): (time::OffsetDateTime, time::OffsetDateTime) = sqlx::query_as(
            "INSERT INTO staff_invites(id,email,role_ids,invited_by,token_hash,locale,created_at,expires_at,request_key,requires_approval,request_proof)
             VALUES ($1,$2,$3,$4,$5,$6,statement_timestamp(),statement_timestamp()+interval '48 hours',$7,$8,$9)
             RETURNING created_at,expires_at",
        )
        .bind(id).bind(email).bind(&roles).bind(actor.account).bind(token_hash(&token))
        .bind(locale).bind(request_key).bind(requires_approval).bind(proof.as_slice()).fetch_one(&mut *tx).await?;
        oteryn_db::outbox::enqueue(
            &mut tx,
            MAIL_KIND,
            &json!({"invite":id,"ciphertext":ciphertext}).to_string(),
            &id.to_string(),
            if requires_approval { expires } else { created },
            DELIVERY_ATTEMPT_BUDGET,
        )
        .await?;
        record(
            &mut tx,
            actor.account,
            id,
            "staff.invite.created",
            json!(null),
            json!({"status":"pending","roles":roles,"requires_approval":requires_approval,"reason":reason}),
        )
        .await?;
        self.auth.session_in(&mut tx, actor).await?;
        require_recent_password(&mut tx, actor).await?;
        tx.commit().await?;
        Ok(id)
    }

    async fn approve(&self, actor: CheckContext, id: Uuid, reason: &str) -> Result<(), Error> {
        let reason = invite_reason(reason)?;
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        let observed = Pending::by_id(&mut tx, id).await?;
        let mut participants = vec![observed.invited_by];
        participants.extend(observed.approved_by);
        rbac::authorize_mutation(&mut tx, &participants, &self.auth, actor, &ISSUE).await?;
        require_recent_password(&mut tx, actor).await?;
        let invite = observed.recheck_locked(&mut tx).await?;
        self.check_approver(&mut tx, actor.account, &invite).await?;
        self.check_manager(&mut tx, invite.invited_by, &invite.role_ids)
            .await?;
        let updated = sqlx::query(
            "UPDATE staff_invites SET requires_approval=true,approved_by=$2 WHERE id=$1
             AND revoked_at IS NULL AND accepted_at IS NULL
             AND expires_at>clock_timestamp()",
        )
        .bind(id)
        .bind(actor.account)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(Error::Denied);
        }
        // The outbox row serializes approval with release. If it is still
        // running, wake this exact claim when it defers.
        sqlx::query(
            "UPDATE outbox SET
                run_after=CASE WHEN state='pending' THEN clock_timestamp() ELSE run_after END,
                mail_wake_attempt=CASE WHEN state='running' THEN attempts END
             WHERE kind=$1 AND idempotency_key=$2 AND state IN ('pending','running')",
        )
        .bind(MAIL_KIND)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        record(
            &mut tx,
            actor.account,
            id,
            "staff.invite.approved",
            json!({"approved_by":invite.approved_by}),
            json!({"approved_by":actor.account,"roles":invite.role_ids,"reason":reason}),
        )
        .await?;
        self.auth.session_in(&mut tx, actor).await?;
        require_recent_password(&mut tx, actor).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn retry_delivery(
        &self,
        actor: CheckContext,
        key: &DeliveryKey,
        id: Uuid,
        attempts: i32,
        reason: &str,
    ) -> Result<(), Error> {
        let reason = invite_reason(reason)?;
        if attempts < 0 {
            return Err(Error::InvalidInput);
        }
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        let observed = Pending::by_id(&mut tx, id).await?;
        if observed.invited_by != actor.account {
            return Err(Error::Denied);
        }
        let approver: Vec<_> = observed.approved_by.into_iter().collect();
        rbac::authorize_mutation(&mut tx, &approver, &self.auth, actor, &ISSUE).await?;
        require_recent_password(&mut tx, actor).await?;

        let digest: Vec<u8> =
            sqlx::query_scalar("SELECT token_hash FROM staff_invites WHERE id=$1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(Error::Denied)?;
        // The displayed attempt fences duplicate submissions even if the job dies again.
        let (job, payload, spent): (Uuid, String, i32) = sqlx::query_as(
            "SELECT id,payload::text,attempts-mail_attempts_credited FROM outbox WHERE kind=$1 AND idempotency_key=$2
             AND state='dead' AND mail_cancelled_at IS NULL AND attempts=$3 AND attempts-mail_attempts_credited<$4 FOR UPDATE",
        )
        .bind(MAIL_KIND)
        .bind(id.to_string())
        .bind(attempts)
        .bind(DELIVERY_ATTEMPT_LIMIT)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Conflict)?;
        let invite = observed.recheck_locked(&mut tx).await?;
        if invite.invited_by != actor.account || invite.awaiting_approval {
            return Err(Error::Denied);
        }
        check_roles(&mut tx, actor.account, &invite.role_ids).await?;
        let (payload_invite, token) = delivery_token(key, &payload).map_err(|_| Error::Conflict)?;
        if payload_invite != id || token_hash(&token) != digest {
            return Err(Error::Conflict);
        }

        // Keep the original encrypted payload and key. The next claim must advance
        // the attempt number so acknowledgements from old worker claims stay fenced.
        let max_attempts = (spent + DELIVERY_ATTEMPT_BUDGET).min(DELIVERY_ATTEMPT_LIMIT);
        sqlx::query(
            "UPDATE outbox SET state='pending', max_attempts=$2, run_after=clock_timestamp(),
             last_error=NULL, updated_at=clock_timestamp() WHERE id=$1",
        )
        .bind(job)
        .bind(max_attempts)
        .execute(&mut *tx)
        .await?;
        record(
            &mut tx,
            actor.account,
            id,
            "staff.invite.delivery_retried",
            json!({"delivery":"dead","attempts":attempts}),
            json!({"delivery":"pending","attempts":attempts,"max_attempts":max_attempts,"reason":reason}),
        )
        .await?;
        self.auth.session_in(&mut tx, actor).await?;
        require_recent_password(&mut tx, actor).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn check_approver(
        &self,
        conn: &mut PgConnection,
        actor: Uuid,
        invite: &Pending,
    ) -> Result<(), Error> {
        if actor == invite.invited_by || !invite.awaiting_approval {
            return Err(Error::Denied);
        }
        let recipient: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1 AND lower(email)=$2)",
        )
        .bind(actor)
        .bind(&invite.email)
        .fetch_one(&mut *conn)
        .await?;
        if recipient {
            return Err(Error::Denied);
        }
        self.check_manager(conn, actor, &invite.role_ids).await
    }

    async fn check_manager(
        &self,
        conn: &mut PgConnection,
        actor: Uuid,
        roles: &[Uuid],
    ) -> Result<(), Error> {
        for permission in ISSUE {
            self.auth.check_subject_in(conn, actor, permission).await?;
        }
        check_roles(conn, actor, roles).await
    }

    async fn revoke(&self, actor: CheckContext, id: Uuid, reason: &str) -> Result<(), Error> {
        let reason = invite_reason(reason)?;
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        rbac::authorize_mutation(&mut tx, &[], &self.auth, actor, &MANAGE).await?;
        let result = sqlx::query(
            "UPDATE staff_invites SET revoked_at=clock_timestamp() WHERE id=$1 AND invited_by=$2
             AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at>clock_timestamp()",
        )
        .bind(id)
        .bind(actor.account)
        .execute(&mut *tx)
        .await?;
        if result.rows_affected() != 1 {
            return Err(Error::Denied);
        }
        record(
            &mut tx,
            actor.account,
            id,
            "staff.invite.revoked",
            json!({"status":"pending"}),
            json!({"status":"revoked","reason":reason}),
        )
        .await?;
        self.auth.session_in(&mut tx, actor).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn accept(&self, actor: CheckContext, token: &str) -> Result<CommittedRotation, Error> {
        if !valid_token(token) {
            return Err(Error::Denied);
        }
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        let digest = token_hash(token);
        let (id, inviter, approver): (Uuid, Uuid, Option<Uuid>) = sqlx::query_as(concat!(
            "SELECT i.id,i.invited_by,i.approved_by FROM staff_invites i
                 WHERE ",
            pending_invite!(),
            " AND i.token_hash=$1"
        ))
        .bind(&digest)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Denied)?;
        if inviter == actor.account {
            return Err(Error::Denied);
        }
        let mut accounts = vec![inviter, actor.account];
        accounts.extend(approver);
        oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        rbac::lock_accounts_and_mutation(&mut tx, &accounts).await?;
        self.auth.session_in(&mut tx, actor).await?;
        let invite = Pending::by_id(&mut tx, id).await?;
        if invite.approved_by != approver || invite.awaiting_approval {
            return Err(Error::Denied);
        }
        self.check_manager(&mut tx, invite.invited_by, &invite.role_ids)
            .await?;
        let id = invite.id;
        let roles = invite.role_ids;
        let result = sqlx::query(
            "UPDATE staff_invites i SET accepted_at=clock_timestamp(),accepted_by=a.id FROM accounts a
             WHERE i.id=$1 AND a.id=$2 AND lower(a.email)=i.email AND a.email_verified_at IS NOT NULL
             AND i.accepted_at IS NULL AND i.revoked_at IS NULL AND i.expires_at>clock_timestamp()",
        )
        .bind(id)
        .bind(actor.account)
        .execute(&mut *tx)
        .await?;
        if result.rows_affected() != 1 {
            return Err(Error::Denied);
        }
        sqlx::query(
            "INSERT INTO account_roles(account_id,role_id)
             SELECT $1, unnest($2::uuid[]) ON CONFLICT DO NOTHING",
        )
        .bind(actor.account)
        .bind(&roles)
        .execute(&mut *tx)
        .await?;
        // Keep only the accepting session and its grant. Previously remembered
        // devices and pending challenges must not acquire staff access.
        let proof = actor.session_proof.ok_or(Error::Denied)?;
        sqlx::query("DELETE FROM web_sessions WHERE account_id=$1 AND id_hash<>$2")
            .bind(actor.account)
            .bind(proof.session_hash.as_slice())
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM account_mfa_tokens WHERE account_id=$1 AND token_hash<>$2")
            .bind(actor.account)
            .bind(proof.grant_hash.as_slice())
            .execute(&mut *tx)
            .await?;
        record(
            &mut tx,
            actor.account,
            id,
            "staff.invite.accepted",
            json!({"status":"pending"}),
            json!({"status":"accepted","roles":roles}),
        )
        .await?;
        self.auth.session_in(&mut tx, actor).await?;
        let rotation =
            reissue_in_transaction(&mut tx, actor.account, &proof.session_hash, None).await?;
        tx.commit().await?;
        Ok(rotation)
    }
}

async fn require_recent_password(
    connection: &mut PgConnection,
    actor: CheckContext,
) -> Result<(), Error> {
    if crate::staff_actions::recent_password_in(connection, actor).await? {
        Ok(())
    } else {
        Err(Error::Denied)
    }
}

fn valid_token(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit())
}

async fn record(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    actor: Uuid,
    id: Uuid,
    action: &str,
    before: serde_json::Value,
    after: serde_json::Value,
) -> Result<(), Error> {
    audit::append(
        tx,
        Entry {
            context: AuditContext {
                actor: Some(actor),
                request_id: Uuid::now_v7(),
            },
            action,
            target: &id.to_string(),
            before,
            after,
        },
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
