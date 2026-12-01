//! Four-eyes grants share the account and RBAC locks of ordinary role changes.
use super::{AccountStateReader, Authorizer, BuiltInRole, Change, CheckContext, Error, Permission};
use crate::audit::{self, AuditContext, Entry};
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

const MANAGE: &[Permission] = &[Permission::Access, Permission::ManageRoles];

#[derive(sqlx::FromRow)]
pub(crate) struct PendingGrant {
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
) -> Result<Vec<PendingGrant>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, version, target, requester, role_key, permissions FROM privileged_role_grants
         WHERE approved_by IS NULL AND operator_approved_at IS NULL AND expires_at > clock_timestamp()
           AND ($1::uuid IS NULL OR id < $1)
         ORDER BY id DESC LIMIT $2",
    )
    .bind(after)
    .bind(limit)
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

async fn subjects(connection: &mut PgConnection, id: Uuid) -> Result<(Uuid, Uuid), Error> {
    sqlx::query_as("SELECT requester, target FROM privileged_role_grants WHERE id=$1")
        .bind(id)
        .fetch_optional(connection)
        .await?
        .ok_or(Error::Denied)
}

async fn expire_other_requests(
    connection: &mut PgConnection,
    target: Uuid,
    role: Uuid,
) -> Result<(), Error> {
    // A request from before this grant must not restore it after later revocation.
    sqlx::query(
        "UPDATE privileged_role_grants SET expires_at=clock_timestamp()
         WHERE role=$1 AND target=$2 AND approved_by IS NULL
           AND operator_approved_at IS NULL AND expires_at>clock_timestamp()",
    )
    .bind(role)
    .bind(target)
    .execute(connection)
    .await?;
    Ok(())
}

impl<A: AccountStateReader> Authorizer<A> {
    /// Completes the initial pair using operator-console authority and a live
    /// request from the independently authenticated first administrator.
    pub async fn approve_initial_role_manager(
        &self,
        id: Uuid,
        expected_target: Uuid,
    ) -> Result<(), Error> {
        if id.get_version_num() != 7 || expected_target.is_nil() {
            return Err(Error::InvalidInput);
        }
        // Read the preceding writer's commit after acquiring the shared RBAC fence.
        let mut tx = self
            .pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        super::mutation_budget(&mut tx).await?;
        let (requester, target) = subjects(&mut tx, id).await?;
        if target != expected_target {
            return Err(Error::Denied);
        }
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
                WHERE rp.permission='admin.roles.manage' AND ar.account_id<>$1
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
        if !eligible {
            return Err(Error::Denied);
        }
        for permission in MANAGE {
            self.check_subject_in(&mut tx, requester, *permission)
                .await?;
        }

        let permitted_role = BuiltInRole::SecurityAdmin;
        let (role, permissions): (Uuid, Vec<String>) = sqlx::query_as(
            "UPDATE privileged_role_grants g SET operator_approved_at=clock_timestamp()
             FROM roles r WHERE g.id=$1 AND g.version=1 AND g.approved_by IS NULL
               AND g.operator_approved_at IS NULL AND g.expires_at>clock_timestamp()
               AND r.id=g.role AND r.built_in AND r.key=$2 AND g.role_key=r.key
             RETURNING g.role, g.permissions",
        )
        .bind(id)
        .bind(permitted_role.key())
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
            || protected_role_snapshot(&mut tx, role).await?.1 != permissions
            || !super::storage::grant(&mut tx, target, role).await?
        {
            return Err(Error::Denied);
        }
        expire_other_requests(&mut tx, target, role).await?;
        audit::append_operator_cli(
            &mut tx,
            Entry {
                context: AuditContext { actor: None, request_id: id },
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

    pub(crate) async fn request_privileged_grant(
        &self,
        context: CheckContext,
        target: Uuid,
        role: Uuid,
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
        if !self.account_active_in(&mut tx, target).await
            || !super::storage::is_protected_role(&mut tx, role).await?
        {
            return Err(Error::Denied);
        }
        let (role_key, permissions) = protected_role_snapshot(&mut tx, role).await?;
        let id = Uuid::now_v7();
        let created = sqlx::query(
            "INSERT INTO privileged_role_grants (id, target, role, requester, role_key, permissions)
             SELECT $1,$2,$3,$4,$5,$6
             WHERE NOT EXISTS (SELECT 1 FROM account_roles WHERE account_id=$2 AND role_id=$3)",
        )
        .bind(id)
        .bind(target)
        .bind(role)
        .bind(context.account)
        .bind(role_key)
        .bind(&permissions)
        .execute(&mut *tx)
        .await?;
        if created.rows_affected() != 1 {
            return Err(Error::Denied);
        }
        audit::append(
            &mut tx,
            Entry {
                context: AuditContext {
                    actor: Some(context.account),
                    request_id: id,
                },
                action: "rbac.role.grant_requested",
                target: &target.to_string(),
                before: serde_json::Value::Null,
                after: json!({"role": role, "permissions": permissions, "version": 1}),
            },
        )
        .await?;
        self.check_grant_manager(&mut tx, context).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn approve_privileged_grant(
        &self,
        context: CheckContext,
        id: Uuid,
        version: i32,
    ) -> Result<(), Error> {
        if id.is_nil() || version <= 0 {
            return Err(Error::InvalidInput);
        }
        let mut tx = self.pool.begin().await?;
        super::mutation_budget(&mut tx).await?;
        // Discover the immutable subjects before acquiring the ordered account locks.
        let (requester, target) = subjects(&mut tx, id).await?;
        if context.account == requester || context.account == target {
            return Err(Error::Denied);
        }
        super::lock_accounts_and_mutation(&mut tx, &[context.account, requester, target]).await?;
        self.check_grant_manager(&mut tx, context).await?;
        for permission in MANAGE {
            self.check_subject_in(&mut tx, requester, *permission)
                .await?;
        }
        if !self.account_active_in(&mut tx, target).await {
            return Err(Error::Denied);
        }
        let (role, role_key, permissions): (Uuid, String, Vec<String>) = sqlx::query_as(
            "UPDATE privileged_role_grants SET version=version+1, approved_by=$3
             WHERE id=$1 AND version=$2 AND approved_by IS NULL
               AND operator_approved_at IS NULL AND expires_at>clock_timestamp()
             RETURNING role, role_key, permissions",
        )
        .bind(id)
        .bind(version)
        .bind(context.account)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Denied)?;
        if protected_role_snapshot(&mut tx, role).await? != (role_key, permissions)
            || !super::storage::grant(&mut tx, target, role).await?
        {
            return Err(Error::Denied);
        }
        expire_other_requests(&mut tx, target, role).await?;
        audit::append(
            &mut tx,
            Entry {
                context: AuditContext { actor: Some(context.account), request_id: id },
                action: "rbac.role.granted",
                target: &target.to_string(),
                before: json!({"role": role, "assigned": false}),
                after: json!({"role": role, "assigned": true, "requested_by": requester, "version": version + 1}),
            },
        )
        .await?;
        self.check_grant_manager(&mut tx, context).await?;
        Change::Grant {
            account: target,
            role,
        }
        .revoke_browser_credentials(&mut tx, context)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
