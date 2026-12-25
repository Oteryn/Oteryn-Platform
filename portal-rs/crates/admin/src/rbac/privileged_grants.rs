//! Four-eyes role changes share the account and RBAC locks of ordinary role changes.
use super::{AccountStateReader, Authorizer, BuiltInRole, Change, CheckContext, Error, Permission};
use crate::audit::{self, AuditContext, Entry};
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Review {
    Grant,
    Revoke,
    DeclineRevoke,
    DeclineGrant,
    WithdrawGrant,
    WithdrawRevoke,
}

impl Review {
    fn permits_actor(self, actor: Uuid, requester: Uuid, target: Uuid) -> bool {
        let withdrawal = matches!(self, Self::WithdrawGrant | Self::WithdrawRevoke);
        actor != target && (actor == requester) == withdrawal
    }
}

const GRANT_PERMISSIONS: &[Permission] = &[
    Permission::Access,
    Permission::ManageRoles,
    Permission::GrantRoles,
];

#[derive(sqlx::FromRow)]
pub(crate) struct PendingGrant {
    pub decision: Option<String>,
    pub decision_actor: Option<Uuid>,
    pub decision_reason: Option<String>,
    pub revocation: bool,
    pub id: Uuid,
    pub version: i32,
    pub target: Uuid,
    pub requester: Uuid,
    pub role_key: String,
    pub permissions: Vec<String>,
}

pub(crate) async fn requests(
    pool: &PgPool,
    after: Option<Uuid>,
    limit: i64,
    include_grants: bool,
) -> Result<Vec<PendingGrant>, sqlx::Error> {
    sqlx::query_as(
        "SELECT g.revocation, g.id, g.version, g.target, g.requester, g.role_key, g.permissions,
                d.action AS decision, d.actor AS decision_actor, d.staff_reason AS decision_reason
         FROM privileged_role_grants g
         LEFT JOIN LATERAL (
             SELECT action,actor,staff_reason FROM audit_log
             WHERE request_id=g.id AND action IN ('rbac.role.request_withdrawn','rbac.role.grant_declined','rbac.role.revoke_declined')
             ORDER BY id DESC LIMIT 1
         ) d ON true
         WHERE (d.action IS NOT NULL OR (g.approved_by IS NULL AND g.declined_by IS NULL
           AND g.operator_approved_at IS NULL AND g.expires_at > clock_timestamp()))
           AND ($3 OR g.revocation) AND ($1::uuid IS NULL OR g.id < $1)
         ORDER BY g.id DESC LIMIT $2",
    )
    .bind(after)
    .bind(limit)
    .bind(include_grants)
    .fetch_all(pool)
    .await
}

async fn protected_role_snapshot(
    connection: &mut PgConnection,
    role: Uuid,
) -> Result<(String, Vec<String>), Error> {
    sqlx::query_as(
        "SELECT r.key, ARRAY(SELECT permission FROM role_permissions WHERE role_id=r.id ORDER BY permission)
         FROM roles r WHERE r.id=$1",
    )
    .bind(role)
    .fetch_optional(&mut *connection)
    .await?
    .ok_or(Error::RoleNotFound)
}

/// Supersede competing requests so they cannot affect a future assignment.
async fn supersede_requests(
    connection: &mut PgConnection,
    target: Uuid,
    role: Uuid,
) -> Result<(), Error> {
    sqlx::query(
        "UPDATE privileged_role_grants SET expires_at=clock_timestamp()
         WHERE role=$1 AND target=$2 AND approved_by IS NULL AND declined_by IS NULL
           AND operator_approved_at IS NULL AND expires_at>clock_timestamp()",
    )
    .bind(role)
    .bind(target)
    .execute(connection)
    .await?;
    Ok(())
}

impl<A: AccountStateReader> Authorizer<A> {
    /// Completes the initial pair of role managers with operator-console
    /// authority and a live grant request from the bootstrap administrator,
    /// who must still be the only role manager. The role is the built-in
    /// `security_admin`; every later privileged grant uses panel approval.
    pub async fn approve_initial_role_manager(
        &self,
        id: Uuid,
        expected_target: Uuid,
    ) -> Result<(), Error> {
        if id.get_version_num() != 7 || expected_target.is_nil() {
            return Err(Error::InvalidInput);
        }
        // Discover immutable subjects before acquiring the ordered account locks.
        let (requester, target): (Uuid, Uuid) = sqlx::query_as(
            "SELECT requester, target FROM privileged_role_grants WHERE id=$1 AND NOT revocation",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::Denied)?;
        if target != expected_target {
            return Err(Error::Denied);
        }
        let mut tx = self.pool.begin().await?;
        super::mutation_budget(&mut tx).await?;
        oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        super::lock_accounts_and_mutation(&mut tx, &[requester, target]).await?;
        let eligible: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT FROM audit_log WHERE actor IS NULL AND action='rbac.first_admin.bootstrapped'
                  AND target=$1::uuid::text
             ) AND NOT EXISTS (
                SELECT FROM audit_log WHERE actor IS NULL AND actor_source='operator-cli'
                  AND action='rbac.role.granted' AND after->>'bootstrap'='second-admin'
             ) AND NOT EXISTS (
                SELECT FROM account_roles ar JOIN role_permissions rp ON rp.role_id=ar.role_id
                WHERE rp.permission IN ('admin.roles.manage','admin.roles.grant') AND ar.account_id<>$1
             ) AND 2 = (
                SELECT count(*) FROM accounts a JOIN account_mfa_totp m ON m.account_id=a.id
                WHERE a.id IN ($1,$2) AND a.status='active' AND a.email_verified_at IS NOT NULL
                  AND m.confirmed AND NOT EXISTS (
                      SELECT FROM account_terminations t WHERE t.account_id=a.id
                        AND t.cancelled_at IS NULL AND t.finalized_at IS NULL
                  )
             )",
        )
        .bind(requester)
        .bind(target)
        .fetch_one(&mut *tx)
        .await?;
        if !eligible || !self.account_active_in(&mut tx, target).await {
            return Err(Error::Denied);
        }
        for permission in GRANT_PERMISSIONS {
            self.check_subject_in(&mut tx, requester, *permission)
                .await?;
        }
        let permitted_role = BuiltInRole::SecurityAdmin;
        let (role, role_key, permissions): (Uuid, String, Vec<String>) = sqlx::query_as(
            "UPDATE privileged_role_grants g SET operator_approved_at=clock_timestamp()
             FROM roles r WHERE g.id=$1 AND g.version=1 AND NOT g.revocation
               AND g.approved_by IS NULL AND g.declined_by IS NULL
               AND g.operator_approved_at IS NULL AND g.expires_at>clock_timestamp()
               AND g.requester=$3 AND g.target=$4
               AND r.id=g.role AND r.built_in AND r.key=$2 AND g.role_key=r.key
             RETURNING g.role, g.role_key, g.permissions",
        )
        .bind(id)
        .bind(permitted_role.key())
        .bind(requester)
        .bind(target)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Denied)?;
        let mut expected: Vec<_> = permitted_role
            .permissions()
            .iter()
            .map(|p| p.as_str())
            .collect();
        expected.sort_unstable();
        if permissions != expected
            || protected_role_snapshot(&mut tx, role).await?
                != (role_key.clone(), permissions.clone())
        {
            return Err(Error::Denied);
        }
        Self::check_contained(&mut tx, requester, &role_key, &permissions).await?;
        if !super::storage::grant(&mut tx, target, role).await? {
            return Err(Error::Denied);
        }
        supersede_requests(&mut tx, target, role).await?;
        audit::append_operator_cli(
            &mut tx,
            Entry {
                context: AuditContext {
                    actor: None,
                    request_id: id,
                },
                action: "rbac.role.granted",
                target: &target.to_string(),
                before: json!({"role": role, "assigned": false}),
                after: json!({"role": role, "assigned": true, "requested_by": requester, "bootstrap": "second-admin"}),
            },
        )
        .await?;
        Change::Grant {
            account: target,
            role,
        }
        .revoke_browser_credentials(&mut tx, CheckContext::new(target))
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// A grant additionally needs the ordinary grant permission, and the role must
    /// stay within what `account` (the requester or the approver) holds itself.
    async fn check_contained(
        connection: &mut PgConnection,
        account: Uuid,
        role_key: &str,
        permissions: &[String],
    ) -> Result<(), Error> {
        // Ownership is never handed out through this workflow.
        if role_key == "owner" {
            return Err(Error::Denied);
        }
        Self::check_permission(&mut *connection, account, Permission::GrantRoles).await?;
        for permission in permissions {
            let permission = permission.parse().map_err(|_| Error::Denied)?;
            Self::check_permission(&mut *connection, account, permission).await?;
        }
        Ok(())
    }

    /// Grants need a recent password confirmation from the acting manager.
    async fn check_grant_step_up(
        connection: &mut PgConnection,
        context: CheckContext,
    ) -> Result<(), Error> {
        if !crate::staff_actions::recent_password_in(connection, context).await? {
            return Err(Error::Denied);
        }
        Ok(())
    }

    async fn check_grant_actor(
        &self,
        connection: &mut PgConnection,
        context: CheckContext,
    ) -> Result<(), Error> {
        if !context.require_staff_mfa || !context.mfa_verified {
            return Err(Error::Denied);
        }
        for permission in GRANT_PERMISSIONS {
            self.check_in(connection, context, *permission).await?;
        }
        Ok(())
    }

    pub(crate) async fn request_privileged_change(
        &self,
        context: CheckContext,
        target: Uuid,
        role: Uuid,
        reason: &'static str,
        request_key: Option<Uuid>,
        revocation: bool,
    ) -> Result<(), Error> {
        if target.is_nil() || role.is_nil() {
            return Err(Error::InvalidInput);
        }
        if target == context.account {
            return Err(Error::Denied);
        }
        let mut tx = self.pool.begin().await?;
        super::mutation_budget(&mut tx).await?;
        super::lock_accounts_and_mutation(&mut tx, &[context.account, target]).await?;
        self.check_grant_actor(&mut tx, context).await?;
        if !revocation && !self.account_active_in(&mut tx, target).await
            || !super::requires_grant_approval(&mut tx, &[role]).await?
        {
            return Err(Error::Denied);
        }
        let (role_key, permissions) = protected_role_snapshot(&mut tx, role).await?;
        if !revocation {
            Self::check_grant_step_up(&mut tx, context).await?;
            Self::check_contained(&mut tx, context.account, &role_key, &permissions).await?;
        }
        let id = match crate::create_receipt::reserve(
            &mut tx,
            if revocation {
                "privileged_revoke"
            } else {
                "privileged_grant"
            },
            context.account,
            request_key,
            json!([target, role, reason]),
        )
        .await
        .map_err(|error| match error {
            crate::create_receipt::Error::Invalid => Error::InvalidInput,
            crate::create_receipt::Error::Conflict => Error::Conflict,
            crate::create_receipt::Error::Storage(error) => error.into(),
        })? {
            crate::create_receipt::Receipt::Fresh(id) => id,
            crate::create_receipt::Receipt::Replay(_) => return Ok(()),
        };
        let created = sqlx::query(
            "INSERT INTO privileged_role_grants
                 (id, target, role, requester, role_key, permissions, revocation, assignment_created_at)
             SELECT $1,$2,$3,$4,$5,$6,$7,
                    CASE WHEN $7 THEN (SELECT created_at FROM account_roles WHERE account_id=$2 AND role_id=$3) END
             WHERE $7 = EXISTS (SELECT 1 FROM account_roles WHERE account_id=$2 AND role_id=$3)",
        )
        .bind(id)
        .bind(target)
        .bind(role)
        .bind(context.account)
        .bind(role_key)
        .bind(&permissions)
        .bind(revocation)
        .execute(&mut *tx)
        .await?;
        if created.rows_affected() != 1 {
            return Err(Error::Denied);
        }
        audit::append_with_reason(
            &mut tx,
            Entry {
                context: AuditContext {
                    actor: Some(context.account),
                    request_id: id,
                },
                action: if revocation {
                    "rbac.role.revoke_requested"
                } else {
                    "rbac.role.grant_requested"
                },
                target: &target.to_string(),
                before: serde_json::Value::Null,
                after: json!({"role": role, "permissions": permissions, "version": 1}),
            },
            Some(reason),
        )
        .await?;
        self.check_grant_actor(&mut tx, context).await?;
        if !revocation {
            Self::check_grant_step_up(&mut tx, context).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn review_privileged_change(
        &self,
        context: CheckContext,
        id: Uuid,
        version: i32,
        review: Review,
        reason: &'static str,
    ) -> Result<(), Error> {
        if id.is_nil() || version <= 0 {
            return Err(Error::InvalidInput);
        }
        // Discover immutable subjects before acquiring the ordered account locks.
        let revocation = matches!(
            review,
            Review::Revoke | Review::DeclineRevoke | Review::WithdrawRevoke
        );
        let withdrawal = matches!(review, Review::WithdrawGrant | Review::WithdrawRevoke);
        // A revocation is bound to the assignment it was requested for: a later
        // re-assignment of the same role has a different created_at.
        let (requester, target, role, assignment): (Uuid, Uuid, Uuid, Option<time::OffsetDateTime>) =
            sqlx::query_as("SELECT requester, target, role, assignment_created_at FROM privileged_role_grants WHERE id=$1 AND revocation=$2")
                .bind(id).bind(revocation)
                .fetch_optional(&self.pool)
                .await?
                .ok_or(Error::Denied)?;
        if !review.permits_actor(context.account, requester, target) {
            return Err(Error::Denied);
        }
        let mut accounts = vec![context.account, requester, target];
        if review == Review::Revoke {
            accounts.extend(self.survivor(target, role).await?);
        }
        let mut tx = self.pool.begin().await?;
        super::mutation_budget(&mut tx).await?;
        oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        super::lock_accounts_and_mutation(&mut tx, &accounts).await?;
        self.check_grant_actor(&mut tx, context).await?;
        for permission in GRANT_PERMISSIONS {
            self.check_subject_in(&mut tx, requester, *permission)
                .await?;
        }
        if !withdrawal && !revocation && !self.account_active_in(&mut tx, target).await {
            return Err(Error::Denied);
        }
        if withdrawal || review == Review::DeclineGrant {
            let (role_key, permissions): (String, Vec<String>) = sqlx::query_as(
                "UPDATE privileged_role_grants SET expires_at=clock_timestamp()
                 WHERE id=$1 AND version=$2 AND approved_by IS NULL AND declined_by IS NULL
                   AND operator_approved_at IS NULL AND expires_at>clock_timestamp()
                 RETURNING role_key, permissions",
            )
            .bind(id)
            .bind(version)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::Denied)?;
            if review == Review::DeclineGrant {
                Self::check_grant_step_up(&mut tx, context).await?;
                if protected_role_snapshot(&mut tx, role).await?
                    != (role_key.clone(), permissions.clone())
                {
                    return Err(Error::Denied);
                }
                for account in [context.account, requester] {
                    Self::check_contained(&mut tx, account, &role_key, &permissions).await?;
                }
            }
            audit::append_with_reason(
                &mut tx,
                Entry {
                    context: AuditContext {
                        actor: Some(context.account),
                        request_id: id,
                    },
                    action: if withdrawal {
                        "rbac.role.request_withdrawn"
                    } else {
                        "rbac.role.grant_declined"
                    },
                    target: &target.to_string(),
                    before: json!({"version":version}),
                    after: json!({"role":role,"requested_by":requester}),
                },
                Some(reason),
            )
            .await?;
            self.check_grant_actor(&mut tx, context).await?;
            tx.commit().await?;
            return Ok(());
        }
        let (role_key, permissions): (String, Vec<String>) = sqlx::query_as(
            "UPDATE privileged_role_grants SET version=CASE WHEN $4 THEN version ELSE version+1 END,
             approved_by=CASE WHEN $4 THEN NULL ELSE $3::uuid END,
             declined_by=CASE WHEN $4 THEN $3::uuid END
             WHERE id=$1 AND version=$2 AND approved_by IS NULL AND declined_by IS NULL
               AND operator_approved_at IS NULL AND expires_at>clock_timestamp()
               AND role=$5 AND requester=$6 AND target=$7 AND revocation=$8
             RETURNING role_key, permissions",
        )
        .bind(id)
        .bind(version)
        .bind(context.account)
        .bind(review == Review::DeclineRevoke)
        .bind(role).bind(requester).bind(target).bind(revocation)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Denied)?;
        if review == Review::DeclineRevoke {
            audit::append_with_reason(
                &mut tx,
                Entry {
                    context: AuditContext {
                        actor: Some(context.account),
                        request_id: id,
                    },
                    action: "rbac.role.revoke_declined",
                    target: &target.to_string(),
                    before: json!({"role": role, "version": version}),
                    after: json!({"role": role, "requested_by": requester, "declined": true}),
                },
                Some(reason),
            )
            .await?;
            self.check_grant_actor(&mut tx, context).await?;
            tx.commit().await?;
            return Ok(());
        }
        if protected_role_snapshot(&mut tx, role).await? != (role_key.clone(), permissions.clone())
        {
            return Err(Error::Denied);
        }
        if !revocation {
            Self::check_grant_step_up(&mut tx, context).await?;
            for account in [context.account, requester] {
                Self::check_contained(&mut tx, account, &role_key, &permissions).await?;
            }
        }
        let change = if revocation {
            if !oteryn_db::protected_role_survives(&mut tx, target, Some(role)).await? {
                return Err(Error::Denied);
            }
            if sqlx::query(
                "DELETE FROM account_roles WHERE account_id=$1 AND role_id=$2 AND created_at=$3",
            )
            .bind(target)
            .bind(role)
            .bind(assignment.ok_or(Error::Denied)?)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                != 1
            {
                return Err(Error::Denied);
            }
            super::storage::revoke_pending_invitations(&mut tx, target, role).await?;
            Change::Revoke {
                account: target,
                role,
            }
        } else {
            let granted = super::storage::grant(&mut tx, target, role)
                .await
                .or_else(|error| {
                    // An account in a reversible assisted email change cannot gain roles.
                    if error
                        .as_database_error()
                        .and_then(|error| error.constraint())
                        == Some("role_grant_assisted_email_reversible")
                    {
                        Ok(false)
                    } else {
                        Err(error)
                    }
                })?;
            if !granted {
                return Err(Error::Denied);
            }
            Change::Grant {
                account: target,
                role,
            }
        };
        supersede_requests(&mut tx, target, role).await?;
        audit::append_with_reason(
            &mut tx,
            Entry {
                context: AuditContext { actor: Some(context.account), request_id: id },
                action: if revocation { "rbac.role.revoked" } else { "rbac.role.granted" },
                target: &target.to_string(),
                before: json!({"role": role, "assigned": revocation}),
                after: json!({"role": role, "assigned": !revocation, "requested_by": requester, "version": version + 1}),
            },
            Some(reason),
        )
        .await?;
        change.revoke_browser_credentials(&mut tx, context).await?;
        self.check_grant_actor(&mut tx, context).await?;
        if !revocation {
            Self::check_grant_step_up(&mut tx, context).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn survivor(&self, account: Uuid, role: Uuid) -> Result<Option<Uuid>, Error> {
        // Discover a potential survivor with bounded keyset batches, without holding
        // the RBAC fence. Its state and membership are rechecked after account locks.
        let mut cursor = None;
        let mut survivor = None;
        loop {
            let batch = crate::web::holder_batch(&self.pool, role, account, cursor).await?;
            if batch.is_empty() {
                break;
            }
            cursor = batch.last().copied();
            for candidate in batch {
                if self.account_active(candidate).await {
                    survivor = Some(candidate);
                    break;
                }
            }
            if survivor.is_some() {
                break;
            }
        }
        Ok(survivor)
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;

    #[test]
    fn role_request_decision_actors() {
        let requester = Uuid::now_v7();
        let target = Uuid::now_v7();
        let staff = Uuid::now_v7();
        for (decision, own) in [
            (Review::WithdrawGrant, true),
            (Review::WithdrawRevoke, true),
            (Review::DeclineGrant, false),
            (Review::Grant, false),
            (Review::Revoke, false),
            (Review::DeclineRevoke, false),
        ] {
            assert_eq!(decision.permits_actor(requester, requester, target), own);
            assert_eq!(decision.permits_actor(staff, requester, target), !own);
            assert!(!decision.permits_actor(target, requester, target));
        }
    }
}
