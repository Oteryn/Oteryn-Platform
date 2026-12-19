//! Readiness for independent portal web and outbox processes.
use super::valid_origin;
use sqlx::{Executor, PgConnection, PgPool, Postgres};
use std::time::Duration;

#[derive(Clone, Copy, Debug)]
pub enum Role {
    Web,
    Worker,
}

impl Role {
    fn name(self, origin: &str) -> String {
        let role = match self {
            Self::Web => "web",
            Self::Worker => "worker",
        };
        format!("oteryn.email-change/{role}/{origin}")
    }
}

/// Web readiness follows the mounted route and its CSRF/MFA configuration.
pub fn configured_web_origin(lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    if lookup("OTERYN_ACCOUNT_EMAIL_CHANGE").as_deref() != Some("true")
        || !lookup("OTERYN_MFA_KEY").is_some_and(|key| crate::mfa::valid_token(&key))
    {
        return None;
    }
    lookup("OTERYN_PUBLIC_ORIGIN")
        .and_then(|origin| oteryn_notify::smtp::public_origin(&origin))
        .filter(|origin| valid_origin(origin))
}

/// Presence is scoped to the configured schema and tied to a dedicated database
/// session. It disappears on disconnect, failover or idle timeout.
pub async fn advertise(
    pool: &PgPool,
    role: Role,
    origin: &str,
) -> Result<PgConnection, sqlx::Error> {
    if !valid_origin(origin) {
        return Err(sqlx::Error::Protocol("invalid email change origin".into()));
    }
    let mut connection = pool.acquire().await?.detach();
    sqlx::query("SET idle_session_timeout = '15s'")
        .execute(&mut connection)
        .await?;
    let locked: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_lock_shared(hashtextextended(current_schema() || '/' || $1, 0))",
    )
    .bind(role.name(origin))
    .fetch_one(&mut connection)
    .await?;
    if !locked {
        return Err(sqlx::Error::Protocol(
            "email change presence unavailable".into(),
        ));
    }
    Ok(connection)
}

pub async fn agreed(
    db: impl Executor<'_, Database = Postgres>,
    origin: &str,
) -> Result<bool, sqlx::Error> {
    if !valid_origin(origin) {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT count(DISTINCT (classid, objid)) = 2 FROM pg_locks
         WHERE locktype = 'advisory' AND mode = 'ShareLock' AND granted AND objsubid = 1
           AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
           AND ((classid::bigint << 32) | objid::bigint) IN (
               hashtextextended(current_schema() || '/' || $1, 0),
               hashtextextended(current_schema() || '/' || $2, 0)
           )",
    )
    .bind(Role::Web.name(origin))
    .bind(Role::Worker.name(origin))
    .fetch_one(db)
    .await
}

/// Keep a role's presence alive for the lifetime of its serving loop.
#[derive(Debug)]
pub struct Presence(tokio::task::JoinHandle<()>);

impl Presence {
    pub fn start(pool: PgPool, role: Role, origin: String) -> Self {
        let task = tokio::spawn(async move {
            let heartbeat = Duration::from_secs(5);
            loop {
                if let Ok(Ok(mut connection)) =
                    tokio::time::timeout(heartbeat, advertise(&pool, role, &origin)).await
                {
                    loop {
                        tokio::time::sleep(heartbeat).await;
                        if !matches!(
                            tokio::time::timeout(
                                heartbeat,
                                sqlx::query("SELECT 1").execute(&mut connection)
                            )
                            .await,
                            Ok(Ok(_))
                        ) {
                            break;
                        }
                    }
                }
                tokio::time::sleep(heartbeat).await;
            }
        });
        Self(task)
    }
}

impl Drop for Presence {
    fn drop(&mut self) {
        self.0.abort();
    }
}
