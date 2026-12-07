//! Four-eyes grants share the account and RBAC locks of ordinary role changes.
use super::{AccountStateReader, Authorizer, Change, CheckContext, Error, Permission};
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
         WHERE approved_by IS NULL AND expires_at > clock_timestamp()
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

impl<A: AccountStateReader> Authorizer<A> {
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
        reason: &'static str,
        request_key: Option<Uuid>,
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
            || !super::requires_grant_approval(&mut tx, &[role]).await?
        {
            return Err(Error::Denied);
        }
        let (role_key, permissions) = protected_role_snapshot(&mut tx, role).await?;
        let id = match crate::create_receipt::reserve(
            &mut tx,
            "privileged_grant",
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
        audit::append_with_reason(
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
            Some(reason),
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
        reason: &'static str,
    ) -> Result<(), Error> {
        if id.is_nil() || version <= 0 {
            return Err(Error::InvalidInput);
        }
        let mut tx = self.pool.begin().await?;
        super::mutation_budget(&mut tx).await?;
        // Discover the immutable subjects before acquiring the ordered account locks.
        let (requester, target): (Uuid, Uuid) =
            sqlx::query_as("SELECT requester, target FROM privileged_role_grants WHERE id=$1")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(Error::Denied)?;
        if context.account == requester || context.account == target {
            return Err(Error::Denied);
        }
        oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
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
             WHERE id=$1 AND version=$2 AND approved_by IS NULL AND expires_at>clock_timestamp()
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
        // A request from before this grant must not restore it after later revocation.
        sqlx::query(
            "UPDATE privileged_role_grants SET expires_at=clock_timestamp()
             WHERE role=$1 AND target=$2 AND approved_by IS NULL AND expires_at>clock_timestamp()",
        )
        .bind(role)
        .bind(target)
        .execute(&mut *tx)
        .await?;
        audit::append_with_reason(
            &mut tx,
            Entry {
                context: AuditContext { actor: Some(context.account), request_id: id },
                action: "rbac.role.granted",
                target: &target.to_string(),
                before: json!({"role": role, "assigned": false}),
                after: json!({"role": role, "assigned": true, "requested_by": requester, "version": version + 1}),
            },
            Some(reason),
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
