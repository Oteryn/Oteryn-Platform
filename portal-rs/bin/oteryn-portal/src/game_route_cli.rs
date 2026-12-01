//! Operator role `oteryn-portal game-route publish --actor <uuid> '<json object>'`.
//!
//! Publishes one world, one channel in it and that channel's native route
//! record (gateway contract §7.3) in every environment, production included,
//! as a one-off `docker compose run` on the host; there is no HTTP surface.
//! The test-only `seed` role keeps its `OTERYN_ENV=testing` guard.
//!
//! Input keys: `worldId`, `name`, `region` (default `local`), `channelId`,
//! `host`, `port`, `tlsServerName`, `version`, `nativeLoginEnabled`
//! (default true), and optional Registry `channelKey`. The route rules are the `seed route` rules: the revision is
//! computed, never taken from input; a higher `version` rotates the record;
//! the same version with other route values, or a lower one, is a conflict.
//! Optional `channelKey` and `directory` metadata can also be updated at the
//! current route version. Omission preserves each field and null withdraws it.
//!
//! `--actor` is the operator's staff account: active and holding
//! `game.world.admin`. A run that changes anything writes one `audit_log` row
//! (`game.route.published`) in the same transaction; an identical rerun
//! changes nothing, writes nothing and prints the same JSON object.
//!
//! | exit | meaning |
//! |---|---|
//! | 0 | published or already published |
//! | 2 | bad input or a conflicting stored record |
//! | 4 | the actor is not an active account holding `game.world.admin` |
//! | 1 | configuration or database unavailable |
use crate::seed::{
    Args, SeedError, bad, bounded, directory_metadata, ensure_route, ensure_world, route_world_id,
    write_channel_directory,
};
use oteryn_admin::{
    audit::{self, AuditContext, Entry},
    rbac::Permission,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::process::ExitCode;
use uuid::Uuid;

const USAGE: &str = "usage: oteryn-portal game-route publish --actor <uuid> '<json object>'";
const ACTION: &str = "game.route.published";

#[derive(Debug, PartialEq, Eq)]
pub enum PublishError {
    Seed(SeedError),
    Denied,
}
impl From<SeedError> for PublishError {
    fn from(error: SeedError) -> Self {
        Self::Seed(error)
    }
}
impl From<sqlx::Error> for PublishError {
    fn from(error: sqlx::Error) -> Self {
        Self::Seed(error.into())
    }
}
impl std::fmt::Display for PublishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Seed(error) => write!(f, "{error}"),
            Self::Denied => f.write_str("denied"),
        }
    }
}
impl std::error::Error for PublishError {}
impl PublishError {
    fn body(&self) -> Value {
        match self {
            Self::Seed(error) => {
                let (kind, reason) = error.parts();
                json!({ "error": kind, "reason": reason })
            }
            Self::Denied => json!({
                "error": "denied",
                "reason": "the actor is not an active account holding game.world.admin",
            }),
        }
    }
    fn exit(&self) -> ExitCode {
        match self {
            Self::Seed(error) => error.exit(),
            Self::Denied => ExitCode::from(4),
        }
    }
}

/// `publish --actor <uuid> <json>` exactly.
pub fn parse_args(args: &[String]) -> Result<(Uuid, Value), PublishError> {
    let [action, flag, actor, input] = args else {
        return Err(bad(USAGE).into());
    };
    if action != "publish" || flag != "--actor" {
        return Err(bad(USAGE).into());
    }
    let actor = Uuid::parse_str(actor)
        .ok()
        .filter(|id| !id.is_nil())
        .ok_or_else(|| bad("--actor must be an account UUID"))?;
    let input = serde_json::from_str(input).map_err(|_| bad("arguments are not JSON"))?;
    Ok((actor, input))
}

/// Publish in one transaction; the actor's roles are locked for its duration.
pub async fn execute(pool: &PgPool, actor: Uuid, input: &Value) -> Result<Value, PublishError> {
    let args = Args::new(input)?;
    args.only(&[
        "worldId",
        "name",
        "region",
        "channelId",
        "host",
        "port",
        "tlsServerName",
        "version",
        "nativeLoginEnabled",
        "channelKey",
        "directory",
    ])?;
    let world = route_world_id(&args)?;
    let name = args.required("name")?;
    let region = args.text("region")?.unwrap_or("local");
    bounded("region", region, 96)?;
    let channel = args
        .uuid("channelId", true)?
        .ok_or_else(|| bad("channelId is required"))?;
    let key = args.text("channelKey")?;
    if key.is_some_and(|key| !oteryn_gameauth::admission::channel_key_valid(key)) {
        return Err(bad("channelKey must match [a-z0-9][a-z0-9-]{0,63}").into());
    }
    let directory = match args.value("directory") {
        None => None,
        Some(Value::Null) => Some((None, None, None)),
        Some(input) => {
            let args = Args::new(input)?;
            args.only(&["name", "pvpType", "region"])?;
            Some(directory_metadata(&args)?)
        }
    };
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    oteryn_admin::rbac::lock_accounts_and_mutation(&mut tx, &[actor]).await?;
    let permitted: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM accounts a JOIN account_roles ar ON ar.account_id=a.id JOIN role_permissions rp ON rp.role_id=ar.role_id WHERE a.id=$1 AND a.status='active' AND rp.permission=$2)")
        .bind(actor)
        .bind(Permission::GameWorldAdmin.as_str())
        .fetch_one(&mut *tx)
        .await?;
    if !permitted {
        return Err(PublishError::Denied);
    }
    oteryn_gameauth::admission::lock_route_publication(&mut tx, world).await?;
    let world_changed = ensure_world(&mut tx, world, name, region).await?;
    let mut route_input = input.clone();
    if let Some(route) = route_input.as_object_mut() {
        route.remove("channelKey");
    }
    let (mut before, mut after) = ensure_route(&mut tx, &Args::new(&route_input)?, world).await?;
    let (old_key, old_name, old_pvp_type, old_region): (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT channel_key,directory_name,directory_pvp_type,directory_region
                        FROM game_channels WHERE world_id=$1 AND channel_id=$2",
    )
    .bind(world)
    .bind(channel)
    .fetch_one(&mut *tx)
    .await?;
    let old_directory = (
        old_name.as_deref(),
        old_pvp_type.as_deref(),
        old_region.as_deref(),
    );
    let new_key = if args.value("channelKey").is_some() {
        key
    } else {
        old_key.as_deref()
    };
    let new_directory = directory.unwrap_or(old_directory);
    if old_key
        .as_deref()
        .zip(new_key)
        .is_some_and(|(old, new)| old != new)
    {
        return Err(
            SeedError::Conflict("the channel already has a different Registry key".into()).into(),
        );
    }
    if old_key.as_deref() != new_key {
        sqlx::query("UPDATE game_channels SET channel_key=$3,updated_at=now() WHERE world_id=$1 AND channel_id=$2")
            .bind(world).bind(channel).bind(new_key).execute(&mut *tx).await
            .map_err(|error| {
                if error.as_database_error().and_then(|e| e.constraint()) == Some("game_channels_world_key") {
                    SeedError::Conflict("channelKey is already published in this world".into())
                } else {
                    error.into()
                }
            })?;
    }
    if old_directory != new_directory {
        write_channel_directory(&mut tx, world, channel, new_directory).await?;
    }
    for (record, key, (name, pvp_type, region)) in [
        (&mut before, old_key.as_deref(), old_directory),
        (&mut after, new_key, new_directory),
    ] {
        record["channelKey"] = json!(key);
        record["directory"] = name.map_or(Value::Null, |name| {
            json!({
                "name": name, "pvpType": pvp_type, "region": region,
            })
        });
    }
    if world_changed || before != after {
        let target = format!(
            "game_channels:{}/{}",
            after["worldId"].as_str().unwrap_or_default(),
            after["channelId"].as_str().unwrap_or_default()
        );
        let mut recorded = after.clone();
        if let Some(map) = recorded.as_object_mut() {
            map.insert("worldName".into(), json!(name));
            map.insert("region".into(), json!(region));
        }
        audit::append(
            &mut tx,
            Entry {
                context: AuditContext {
                    actor: Some(actor),
                    request_id: Uuid::now_v7(),
                },
                action: ACTION,
                target: &target,
                before,
                after: recorded,
            },
        )
        .await
        .map_err(|_| SeedError::Unavailable("audit"))?;
    }
    tx.commit().await?;
    let mut out = after;
    if let Some(map) = out.as_object_mut() {
        map.insert("entity".into(), json!("game-route"));
        map.insert("worldName".into(), json!(name));
        map.insert("region".into(), json!(region));
    }
    Ok(out)
}

async fn run(args: &[String]) -> Result<Value, PublishError> {
    let (actor, input) = parse_args(args)?;
    let config = oteryn_core::Config::from_env()
        .map_err(|_| SeedError::Unavailable("OTERYN_DATABASE_URL is not configured"))?;
    let pool = oteryn_web::session::configured_pool(config.database_url())
        .map_err(|_| SeedError::Unavailable("database"))?;
    let result = execute(&pool, actor, &input).await;
    pool.close().await;
    result
}

/// Entry point; prints exactly one JSON object on stdout.
pub async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(2).collect();
    match run(&args).await {
        Ok(value) => {
            println!("{value}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            println!("{}", error.body());
            error.exit()
        }
    }
}

#[cfg(test)]
#[path = "game_route_cli_tests.rs"]
mod tests;
