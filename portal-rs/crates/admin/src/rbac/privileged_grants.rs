//! Four-eyes role changes share the account and RBAC locks of ordinary role changes.
use super::{AccountStateReader, Authorizer, Change, CheckContext, Error, Permission};
use crate::audit::{self, AuditContext, Entry};
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Review {
    Grant,
    Revoke,
    DeclineRevoke,
}

const MANAGE: &[Permission] = &[Permission::Access, Permission::ManageRoles];

#[derive(sqlx::FromRow)]
pub(crate) struct PendingGrant {
    pub revocation: bool,
    pub id: Uuid,
    pub version: i32,
    pub target: Uuid,
    pub requester: Uuid,
    pub role_key: String,
    pub permissions: Vec<String>,
}

pub(crate) async fn pending(
    pool: &PgPool,
    after: Option<Uuid>,
    limit: i64,
    include_grants: bool,
) -> Result<Vec<PendingGrant>, sqlx::Error> {
    sqlx::query_as(
        "SELECT revocation, id, version, target, requester, role_key, permissions FROM privileged_role_grants
         WHERE approved_by IS NULL AND declined_by IS NULL AND expires_at > clock_timestamp()
           AND ($3 OR revocation) AND ($1::uuid IS NULL OR id < $1)
         ORDER BY id DESC LIMIT $2",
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

impl<A: AccountStateReader> Authorizer<A> {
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

    async fn check_grant_manager(
        &self,
        connection: &mut PgConnection,
        context: CheckContext,
    ) -> Result<(), Error> {
        if !context.require_staff_mfa || !context.mfa_verified {
            return Err(Error::Denied);
        }
        for permission in MANAGE {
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
        self.check_grant_manager(&mut tx, context).await?;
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
        self.check_grant_manager(&mut tx, context).await?;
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
        let revocation = review != Review::Grant;
        // A revocation is bound to the assignment it was requested for: a later
        // re-assignment of the same role has a different created_at.
        let (requester, target, role, assignment): (Uuid, Uuid, Uuid, Option<time::OffsetDateTime>) =
            sqlx::query_as("SELECT requester, target, role, assignment_created_at FROM privileged_role_grants WHERE id=$1 AND revocation=$2")
                .bind(id).bind(revocation)
                .fetch_optional(&self.pool)
                .await?
                .ok_or(Error::Denied)?;
        if context.account == requester || context.account == target {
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
        self.check_grant_manager(&mut tx, context).await?;
        for permission in MANAGE {
            self.check_subject_in(&mut tx, requester, *permission)
                .await?;
        }
        if !revocation && !self.account_active_in(&mut tx, target).await {
            return Err(Error::Denied);
        }
        let (role_key, permissions): (String, Vec<String>) = sqlx::query_as(
            "UPDATE privileged_role_grants SET version=CASE WHEN $4 THEN version ELSE version+1 END,
             approved_by=CASE WHEN $4 THEN NULL ELSE $3::uuid END,
             declined_by=CASE WHEN $4 THEN $3::uuid END
             WHERE id=$1 AND version=$2 AND approved_by IS NULL AND declined_by IS NULL AND expires_at>clock_timestamp()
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
            self.check_grant_manager(&mut tx, context).await?;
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
        // Supersede competing requests so they cannot affect a future assignment.
        sqlx::query(
            "UPDATE privileged_role_grants SET expires_at=clock_timestamp()
             WHERE role=$1 AND target=$2 AND approved_by IS NULL AND declined_by IS NULL AND expires_at>clock_timestamp()",
        )
        .bind(role)
        .bind(target)
        .execute(&mut *tx)
        .await?;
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
        self.check_grant_manager(&mut tx, context).await?;
        change.revoke_browser_credentials(&mut tx, context).await?;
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
