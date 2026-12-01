use super::{AccountState, AccountStateReader, Authorizer, CheckContext, Error, Permission};
use crate::audit::{self, AuditContext, Entry};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use uuid::Uuid;

/// Changes require `admin.roles.manage`. Protected panel grants use the
/// independent approval workflow.
#[derive(Debug)]
pub enum Change<'a> {
    CreateRole {
        key: &'a str,
        permissions: &'a [Permission],
    },
    SetPermissions {
        role: Uuid,
        permissions: &'a [Permission],
    },
    Grant {
        account: Uuid,
        role: Uuid,
    },
    Revoke {
        account: Uuid,
        role: Uuid,
    },
}

impl Change<'_> {
    pub(crate) async fn revoke_browser_credentials(
        &self,
        connection: &mut sqlx::PgConnection,
        context: CheckContext,
    ) -> Result<(), Error> {
        let (account, role) = match self {
            Self::CreateRole { .. } => return Ok(()),
            Self::SetPermissions { role, .. } => (None, Some(*role)),
            Self::Grant { account, .. } | Self::Revoke { account, .. } => (Some(*account), None),
        };
        let expiry = super::SessionExpiry::capture(connection, context).await?;
        sqlx::query("WITH affected AS (SELECT $1::uuid AS id WHERE $1 IS NOT NULL UNION ALL SELECT account_id FROM account_roles WHERE role_id=$2),
            revoked_sessions AS (DELETE FROM web_sessions WHERE account_id IN (SELECT id FROM affected))
            DELETE FROM account_mfa_tokens WHERE account_id IN (SELECT id FROM affected)")
            .bind(account).bind(role).execute(&mut *connection).await?;
        expiry.check(connection).await
    }
}

impl<A: AccountStateReader> Authorizer<A> {
    /// Commits the role change and its audit together. A no-op writes no audit entry.
    /// All role writers serialize, including the authorization check, preventing a
    /// revoked manager from racing a later mutation through this API.
    pub async fn change(
        &self,
        context: CheckContext,
        request_id: Uuid,
        change: Change<'_>,
    ) -> Result<Option<Uuid>, Error> {
        self.change_impl(context, request_id, change, false, None)
            .await
    }

    /// Browser role edits cannot bypass privileged-grant approval or alter the
    /// roles responsible for administrator survival.
    pub async fn change_from_panel(
        &self,
        context: CheckContext,
        request_id: Uuid,
        change: Change<'_>,
    ) -> Result<Option<Uuid>, Error> {
        self.change_impl(context, request_id, change, true, None)
            .await
    }

    pub(crate) async fn replace_permissions_from_panel(
        &self,
        context: CheckContext,
        request_id: Uuid,
        role: Uuid,
        permissions: &[Permission],
        revision: &str,
    ) -> Result<Option<Uuid>, Error> {
        self.change_impl(
            context,
            request_id,
            Change::SetPermissions { role, permissions },
            true,
            Some(revision),
        )
        .await
    }

    async fn change_impl(
        &self,
        context: CheckContext,
        request_id: Uuid,
        change: Change<'_>,
        panel: bool,
        expected_revision: Option<&str>,
    ) -> Result<Option<Uuid>, Error> {
        if request_id.is_nil() {
            return Err(Error::InvalidInput);
        }
        self.validate_account(context).await?;
        let mut tx = self.pool.begin().await?;
        crate::rbac::mutation_budget(&mut tx).await?;
        let members = match &change {
            Change::SetPermissions { role, .. } => role_holders(&mut tx, *role).await?,
            Change::Grant { account, .. } | Change::Revoke { account, .. } => vec![*account],
            Change::CreateRole { .. } => Vec::new(),
        };
        super::authorize_mutation_with_resources(
            &mut tx,
            &members,
            |connection| {
                let affected = members.clone();
                Box::pin(async move {
                    sqlx::query("SELECT id_hash FROM web_sessions WHERE account_id=ANY($1) ORDER BY account_id,id_hash FOR UPDATE")
                        .bind(affected).execute(connection).await?;
                    Ok(())
                })
            },
            self,
            context,
            &[Permission::ManageRoles],
        )
        .await?;
        if let Change::SetPermissions { role, .. } = &change
            && role_holders(&mut tx, *role).await? != members
        {
            // A concurrent grant or revoke changed the required account lock set.
            return Err(Error::Conflict);
        }
        self.check_in(&mut tx, context, Permission::ManageRoles)
            .await?;
        if panel {
            self.check_in(&mut tx, context, Permission::Access).await?;
            match &change {
                Change::CreateRole { permissions, .. }
                | Change::SetPermissions { permissions, .. }
                    if permissions.contains(&Permission::ManageRoles) =>
                {
                    return Err(Error::Denied);
                }
                _ => {}
            }
            let protected_role = match &change {
                Change::SetPermissions { role, .. } | Change::Grant { role, .. } => Some(*role),
                _ => None,
            };
            if let Some(role) = protected_role
                && is_protected_role(&mut tx, role).await?
            {
                return Err(Error::Denied);
            }
        }
        let (action, target, before, after, result) = match change {
            Change::CreateRole { key, permissions } => {
                validate_key(key)?;
                validate_permissions(permissions)?;
                restrict_analytics(key, false, permissions)?;
                let role: Uuid = sqlx::query_scalar(
                    "INSERT INTO roles (key) VALUES ($1) ON CONFLICT (key) DO NOTHING RETURNING id",
                )
                .bind(key)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(Error::Conflict)?;
                write_permissions(&mut tx, role, permissions).await?;
                (
                    "rbac.role.created",
                    role.to_string(),
                    Value::Null,
                    json!({"key": key, "permissions": permission_ids(permissions)}),
                    role,
                )
            }
            Change::SetPermissions { role, permissions } => {
                validate_permissions(permissions)?;
                if role.is_nil() {
                    return Err(Error::InvalidInput);
                }
                let (key, built_in, updated_at, before): (
                    String,
                    bool,
                    OffsetDateTime,
                    Vec<String>,
                ) = sqlx::query_as(
                    "SELECT key, built_in, updated_at,
                                ARRAY(SELECT permission FROM role_permissions
                                      WHERE role_id = roles.id ORDER BY permission)
                         FROM roles WHERE id = $1",
                )
                .bind(role)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(Error::RoleNotFound)?;
                restrict_analytics(&key, built_in, permissions)?;
                if panel {
                    let expected = expected_revision.ok_or(Error::InvalidInput)?;
                    if expected != permission_revision(role, updated_at, &before) {
                        return Err(Error::Conflict);
                    }
                }
                let after = permission_ids(permissions);
                // Nobody widens a role they hold themselves; narrowing stays allowed.
                if after.iter().any(|p| !before.iter().any(|b| b == p)) {
                    let held: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM account_roles WHERE account_id=$1 AND role_id=$2)",
                    )
                    .bind(context.account)
                    .bind(role)
                    .fetch_one(&mut *tx)
                    .await?;
                    if held {
                        return Err(Error::Denied);
                    }
                }
                if before == after {
                    self.check_in(&mut tx, context, Permission::ManageRoles)
                        .await?;
                    if panel {
                        self.check_in(&mut tx, context, Permission::Access).await?;
                    }
                    tx.commit().await?;
                    return Ok(None);
                }
                sqlx::query("DELETE FROM role_permissions WHERE role_id = $1")
                    .bind(role)
                    .execute(&mut *tx)
                    .await?;
                write_permissions(&mut tx, role, permissions).await?;
                // Advance even if the clock stalls or an older transaction takes the fence later.
                sqlx::query("UPDATE roles SET updated_at =
                    GREATEST(clock_timestamp(), updated_at + interval '1 microsecond') WHERE id = $1")
                    .bind(role)
                    .execute(&mut *tx)
                    .await?;
                (
                    "rbac.role.permissions_changed",
                    role.to_string(),
                    json!({"permissions": before}),
                    json!({"permissions": after}),
                    role,
                )
            }
            Change::Grant { account, role } | Change::Revoke { account, role } => {
                if account.is_nil() {
                    return Err(Error::InvalidInput);
                }
                require_role(&mut tx, role).await?;
                let grant = matches!(change, Change::Grant { .. });
                // Nobody grants a role to themselves; another manager must.
                if grant && account == context.account {
                    return Err(Error::Denied);
                }
                // Revocation must remain possible even for a disabled or deleted account.
                if grant
                    && !matches!(
                        self.accounts.state_in(&mut tx, account).await,
                        Ok(AccountState::Active)
                    )
                {
                    return Err(Error::Denied);
                }
                if !grant
                    && !oteryn_db::protected_role_survives(&mut tx, account, Some(role)).await?
                {
                    return Err(Error::Denied);
                }
                let affected = if grant {
                    u64::from(self::grant(&mut tx, account, role).await?)
                } else {
                    sqlx::query("DELETE FROM account_roles WHERE account_id = $1 AND role_id = $2")
                        .bind(account)
                        .bind(role)
                        .execute(&mut *tx)
                        .await?
                        .rows_affected()
                };
                if affected == 0 {
                    self.check_in(&mut tx, context, Permission::ManageRoles)
                        .await?;
                    if panel {
                        self.check_in(&mut tx, context, Permission::Access).await?;
                    }
                    tx.commit().await?;
                    return Ok(None);
                }
                (
                    if grant {
                        "rbac.role.granted"
                    } else {
                        "rbac.role.revoked"
                    },
                    account.to_string(),
                    json!({"role": role, "assigned": !grant}),
                    json!({"role": role, "assigned": grant}),
                    role,
                )
            }
        };
        audit::append(
            &mut tx,
            Entry {
                context: AuditContext {
                    actor: Some(context.account),
                    request_id,
                },
                action,
                target: &target,
                before,
                after,
            },
        )
        .await?;
        self.check_in(&mut tx, context, Permission::ManageRoles)
            .await?;
        if panel {
            self.check_in(&mut tx, context, Permission::Access).await?;
        }
        change.revoke_browser_credentials(&mut tx, context).await?;
        tx.commit().await?;
        Ok(Some(result))
    }
}

pub(super) async fn is_protected_role(
    connection: &mut sqlx::PgConnection,
    role: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM roles r WHERE r.id=$1 AND
         (r.key IN ('owner','platform_admin') OR EXISTS(
            SELECT 1 FROM role_permissions rp WHERE rp.role_id=r.id AND rp.permission='admin.roles.manage'
         )))",
    )
    .bind(role)
    .fetch_one(connection)
    .await
}

impl<A: AccountStateReader> Authorizer<A> {
    /// Navigation uses the destination operation's permission after the console flag check.
    pub(crate) async fn check_console_section(
        &self,
        context: CheckContext,
        operation: crate::console::Operation,
    ) -> Result<(), Error> {
        self.check_with_game_flags(
            context,
            operation.permission().parse().map_err(|_| Error::Denied)?,
            super::GamePermissionFlags {
                enabled: true,
                deploy: false,
            },
        )
        .await
    }
}

pub(super) async fn grant(
    connection: &mut sqlx::PgConnection,
    account: Uuid,
    role: Uuid,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "INSERT INTO account_roles (account_id, role_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(account)
    .bind(role)
    .execute(connection)
    .await?
    .rows_affected()
        == 1)
}

pub(super) fn validate_key(key: &str) -> Result<(), Error> {
    if key.is_empty()
        || key.len() > 64
        || !key.as_bytes()[0].is_ascii_lowercase()
        || !key
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
    {
        return Err(Error::InvalidInput);
    }
    Ok(())
}

fn validate_permissions(permissions: &[Permission]) -> Result<(), Error> {
    let ids = permission_ids(permissions);
    if ids.len() != permissions.len() {
        return Err(Error::InvalidInput);
    }
    Ok(())
}

/// The set also detects permission changes made by migrations that leave updated_at alone.
pub(crate) fn permission_revision(
    role: Uuid,
    updated_at: OffsetDateTime,
    permissions: &[String],
) -> String {
    let mut hash = Sha256::new();
    hash.update(role.as_bytes());
    hash.update(updated_at.unix_timestamp_nanos().to_be_bytes());
    for permission in permissions {
        hash.update(permission.as_bytes());
        hash.update([0]);
    }
    format!("{:x}", hash.finalize())
}

fn permission_ids(permissions: &[Permission]) -> Vec<&'static str> {
    let mut ids: Vec<_> = permissions.iter().map(|p| p.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

async fn require_role(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    role: Uuid,
) -> Result<(), Error> {
    if role.is_nil() {
        return Err(Error::InvalidInput);
    }
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM roles WHERE id = $1)")
        .bind(role)
        .fetch_one(&mut **tx)
        .await?;
    if !exists {
        return Err(Error::RoleNotFound);
    }
    Ok(())
}

async fn write_permissions(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    role: Uuid,
    permissions: &[Permission],
) -> Result<(), Error> {
    for permission in permissions {
        sqlx::query("INSERT INTO role_permissions (role_id, permission) VALUES ($1, $2)")
            .bind(role)
            .bind(permission.as_str())
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

fn restrict_analytics(key: &str, built_in: bool, permissions: &[Permission]) -> Result<(), Error> {
    if (key != "platform_admin" || !built_in)
        && permissions.iter().any(|p| {
            matches!(
                p,
                Permission::AdminAnalyticsView | Permission::AdminAnalyticsExport
            )
        })
    {
        return Err(Error::Denied);
    }
    Ok(())
}

async fn role_holders(
    connection: &mut sqlx::PgConnection,
    role: Uuid,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar("SELECT account_id FROM account_roles WHERE role_id=$1 ORDER BY account_id")
        .bind(role)
        .fetch_all(connection)
        .await
}
