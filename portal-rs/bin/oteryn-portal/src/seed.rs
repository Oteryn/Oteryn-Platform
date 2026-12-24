//! Test-only seed commands for the cross-repository E2E harness
//! (`portal-rs/e2e/harness.mjs`): `oteryn-portal seed <entity> '<json object>'`.
//!
//! Each command is an idempotent ensure: running it again with the same input
//! changes nothing and prints the same single JSON object on stdout. Different
//! input for an existing key is a conflict unless the entity supports updates.
//! Commands run in testing. Admission custody commands and `oauth-native-client`
//! also run in preprod.
//!
//! | entity | table | output |
//! |---|---|---|
//! | `account` | `accounts` | `accountId`, `email`, `status`, `nativeSecurityGeneration` |
//! | `world` | `world_status` | `worldId`, `name`, `region` (+ `notStored`) |
//! | `oauth-native-client` | `oauth_native_clients` | `clientId` and its four flags |
//! | `signing-trust` | `native_game_signing_trust_*` + retained witness | `issuer`, `profile`, `purpose`, `keyId`, `publicKey`, `issuerRevision` |
//! | `bootstrap-intent` | `character_bootstrap_intents` | `operationId`, `issuerDecisionId`, `sourceRevision`, `issuedAtSource`, `expiresAtSource`, `intentSha256` |
//! | `character-service-order` | `character_commands` and `character_service_orders` | `operationId` for a historical order pending Game reconciliation |
//! | `account-mfa` | `account_mfa_totp` (via `oteryn_identity::mfa`) | `accountId`, `totpSecret`, `algorithm`, `digits`, `period`, `recoveryCodes` |
//! | `channel` | `game_channels` (no route, login disabled) | the channel's current record |
//! | `channel-directory` | `game_channels` client directory metadata | `worldId`, `channelId`, `name`, `pvpType`, `region` (tagged `channelDirectory`) |
//! | `route` | `game_channels` route record (gateway contract §7.3, mode 34a) | `worldId`, `channelId`, `host`, `port`, `tlsServerName`, `version`, `routeRevision`, `nativeLoginEnabled` |
//! | `signing-custody` | encrypted key custody files + `native_game_signing_trust_*` + retained witness | `issuer`, `profile`, `purpose`, `keyId`, `publicKey`, the file paths and the issuer's `env` |
//! | `signing-key` | existing admission custody and its witnessed trust registry | `issuer`, `profile`, `purpose`, `keyId`, `publicKey`, `state` |
//! | `store-catalog`, `coin-credit`, `loyalty` | store catalogue, wallet ledger, Premium ledger (see `seed_commerce.rs`) | the stored record |
//!
//! `account-mfa` needs the portal's `OTERYN_MFA_KEY`. The secret exists only at
//! enrolment, so a second run for an enrolled account is a conflict.
//!
//! `channel-directory` replaces the display metadata for a channel in a seeded
//! world. Supply `worldId`, `channelId`, `name`, `pvpType` and `region`.
//! Explicitly set all three metadata fields to `null` to withdraw the channel.
//!
//! `route` stores the record the T19c issuer selects; its revision is computed
//! by `oteryn_gameauth::admission::route_revision`, never taken from input. A
//! higher `version` replaces the record (rotation); the same version with other
//! values, or a lower version, is a conflict.
//! `signing-custody` provisions T19c grant issuance (gateway contract §9): an
//! owner-only wrapping key, the encrypted custody snapshot with one Active
//! Ed25519 key and its §9.2 trust publication. It also runs with
//! `OTERYN_ENV=preprod`, where issuance is permitted; a rerun reuses the key and
//! never rotates it. Private and wrapping key bytes are never printed.
//!
//! `seed signing-key '{"action":"stage","directory":"/issuer/custody","keyId":"new-kid"}'`
//! uses the same directory, purpose and witness as `signing-custody`. Set
//! `PORTAL_NATIVE_ADMISSION_GRANTS_ENABLED=true` for the command in testing or preprod.
//! Run each operation as the custody owner while the issuer is stopped so it
//! can acquire the custody lock. Restart the issuer between steps to continue
//! serving. Stage publishes Next. Activate refuses until the publication overlap
//! elapses. Retire takes the old key id once the last reserved grant expiry plus
//! ten seconds has passed, up to 70 seconds after the last grant ended. Revoke immediately removes the target key from public
//! trust. Retry an interrupted command with the same action and id. A retained
//! witness ahead of the registry requires owner reconciliation.
//!
//! `native-evidence` answers `not_applicable`: portal-rs observes evidence live
//! and its first observation bootstraps the retained witness, so no reconcile
//! step exists.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use oteryn_characters::bootstrap::issue;
use oteryn_characters::commands::Error as CharacterError;
use oteryn_characters::services::{self, Action, Request, Services};
#[cfg(test)]
use oteryn_gameauth::evidence::{Witness, trust_state_namespace};
use oteryn_gameauth::{
    admission::{self, route_names_valid, route_revision},
    keys::{self, PublicTrustRegistry},
};
use oteryn_identity::mfa::Mfa;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};
use std::{
    fmt,
    path::{Path, PathBuf},
    process::ExitCode,
};
use uuid::Uuid;

/// Witness directory shared with the native evidence producer.
pub const WITNESS_DIRECTORY: &str = "GAME_AUTH_NATIVE_EVIDENCE_HIGH_WATER_DIRECTORY";
/// Fixed client id used when `oauth-native-client` gets none.
pub const DEFAULT_NATIVE_CLIENT: &str = "019a0000-0000-7000-8000-0000000c11e7";
const RECOVERY_ISSUER: &str = "urn:oteryn:platform:game-recovery";
const RECOVERY_PROFILE: &str = "oteryn-reauth-recovery-v1";
const RECOVERY_PURPOSE: &str = "existing_actor_recovery";
const NOT_STORED_WORLD: &str =
    "world host, port and slug are not stored; a route record is seeded with the `route` entity";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeedError {
    BadInput(String),
    Conflict(String),
    NotApplicable(&'static str),
    Unavailable(&'static str),
}
impl fmt::Display for SeedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (kind, reason) = self.parts();
        write!(f, "{kind}: {reason}")
    }
}
impl std::error::Error for SeedError {}
impl SeedError {
    pub(crate) fn parts(&self) -> (&'static str, &str) {
        match self {
            Self::BadInput(r) => ("bad_input", r),
            Self::Conflict(r) => ("conflict", r),
            Self::NotApplicable(r) => ("not_applicable", r),
            Self::Unavailable(r) => ("unavailable", r),
        }
    }
    pub(crate) fn exit(&self) -> ExitCode {
        match self {
            Self::BadInput(_) | Self::Conflict(_) => ExitCode::from(2),
            Self::NotApplicable(_) => ExitCode::from(3),
            Self::Unavailable(_) => ExitCode::FAILURE,
        }
    }
}
impl From<sqlx::Error> for SeedError {
    fn from(_: sqlx::Error) -> Self {
        Self::Unavailable("database")
    }
}
pub(crate) fn bad(reason: impl Into<String>) -> SeedError {
    SeedError::BadInput(reason.into())
}

/// Settings read from the environment once per invocation.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub witness_directory: Option<PathBuf>,
    /// The issuer's trust scope purpose (`GAME_AUTH_NATIVE_EVIDENCE_FRESH_KEY_PURPOSE`).
    pub key_purpose: Option<String>,
    /// The portal's MFA cipher (`OTERYN_MFA_KEY`); its Debug output is redacted.
    pub mfa: Option<Mfa>,
    /// `OTERYN_ENV=testing`, read by the store; the commerce seeds refuse without it.
    pub testing_seed: Option<oteryn_store::premium::repository::TestingSeed>,
}

/// Entry point for `oteryn-portal seed`; prints exactly one JSON object.
pub async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let result = run(&args).await;
    let (body, code) = match result {
        Ok(value) => (value, ExitCode::SUCCESS),
        Err(error) => {
            let (kind, reason) = error.parts();
            (json!({ "error": kind, "reason": reason }), error.exit())
        }
    };
    println!("{body}");
    code
}

async fn run(args: &[String]) -> Result<Value, SeedError> {
    run_in(std::env::var("OTERYN_ENV").ok().as_deref(), args).await
}

fn check_seed_environment(
    environment: Option<&str>,
    entity: Option<&str>,
    lifecycle_flag: Option<&str>,
) -> Result<(), SeedError> {
    let issues_grants = matches!(environment, Some("testing" | "preprod"));
    match entity {
        Some("signing-custody") if !issues_grants => Err(SeedError::Unavailable(
            "signing-custody runs only with OTERYN_ENV=testing or preprod",
        )),
        Some("signing-key") if !issues_grants => Err(SeedError::Unavailable(
            "signing-key runs only with OTERYN_ENV=testing or preprod",
        )),
        Some("signing-key") if lifecycle_flag != Some("true") => Err(SeedError::Unavailable(
            "signing-key requires PORTAL_NATIVE_ADMISSION_GRANTS_ENABLED=true",
        )),
        // An operator opts the desktop client in; no account or secret is involved.
        Some("oauth-native-client") if !issues_grants => Err(SeedError::Unavailable(
            "oauth-native-client runs only with OTERYN_ENV=testing or preprod",
        )),
        Some("signing-custody" | "signing-key" | "oauth-native-client") => Ok(()),
        _ if environment != Some("testing") => Err(SeedError::Unavailable(
            "seed runs only with OTERYN_ENV=testing",
        )),
        _ => Ok(()),
    }
}

async fn run_in(environment: Option<&str>, args: &[String]) -> Result<Value, SeedError> {
    check_seed_environment(
        environment,
        args.first().map(String::as_str),
        std::env::var(admission::GRANTS_ENABLED).ok().as_deref(),
    )?;
    let entity = args
        .first()
        .ok_or_else(|| bad("usage: oteryn-portal seed <entity> '<json object>'"))?;
    let input: Value = match args.get(1).map(String::as_str) {
        Some("-") => {
            use std::io::Read;
            let mut input = Vec::new();
            std::io::stdin()
                .take(65_537)
                .read_to_end(&mut input)
                .map_err(|_| bad("could not read seed input"))?;
            if input.len() > 65_536 {
                return Err(bad("seed input is too large"));
            }
            serde_json::from_slice(&input).map_err(|_| bad("arguments are not JSON"))?
        }
        Some(raw) => serde_json::from_str(raw).map_err(|_| bad("arguments are not JSON"))?,
        None => json!({}),
    };
    if args.len() > 2 {
        return Err(bad("expected one JSON object argument"));
    }
    let config = oteryn_core::Config::from_env()
        .map_err(|_| SeedError::Unavailable("OTERYN_DATABASE_URL is not configured"))?;
    let pool = oteryn_web::session::configured_pool(config.database_url())
        .map_err(|_| SeedError::Unavailable("database"))?;
    let settings = Settings {
        witness_directory: std::env::var_os(WITNESS_DIRECTORY).map(PathBuf::from),
        key_purpose: std::env::var(admission::KEY_PURPOSE).ok(),
        mfa: Mfa::configured(pool.clone()).ok(),
        testing_seed: oteryn_store::premium::repository::TestingSeed::from_env(),
    };
    let result = execute(&pool, &settings, entity, &input).await;
    pool.close().await;
    result
}

/// Dispatch one seed command.
pub async fn execute(
    pool: &PgPool,
    settings: &Settings,
    entity: &str,
    input: &Value,
) -> Result<Value, SeedError> {
    let args = Args::new(input)?;
    match entity {
        "account" => account(pool, &args).await,
        "world" => world(pool, &args).await,
        "query-catalog" => query_catalog(pool, &args).await,
        "oauth-native-client" => oauth_native_client(pool, &args).await,
        "signing-trust" => signing_trust(pool, settings, &args).await,
        "signing-custody" => signing_custody(pool, settings, &args).await,
        "signing-key" => signing_key(pool, settings, &args).await,
        "bootstrap-intent" => bootstrap_intent(pool, &args).await,
        "character-service-order" => character_service_order(pool, &args).await,
        "account-mfa" => account_mfa(settings, &args).await,
        "channel" => channel(pool, &args).await,
        "channel-directory" => channel_directory(pool, &args).await,
        "route" => route(pool, &args).await,
        "store-catalog" => commerce::store_catalog(pool, settings, &args).await,
        "coin-credit" => commerce::coin_credit(pool, settings, &args).await,
        "loyalty" => commerce::loyalty(pool, settings, &args).await,
        "native-evidence" => Err(SeedError::NotApplicable(
            "evidence is observed live; the first observation bootstraps the retained witness",
        )),
        _ => Err(bad(format!("unknown entity {entity:?}"))),
    }
}

/// Create a historical order using the real service on the disposable outbox DB.
async fn character_service_order(pool: &PgPool, args: &Args<'_>) -> Result<Value, SeedError> {
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(pool)
        .await?;
    if !database.starts_with("portal_e2e_") {
        return Err(bad(
            "character-service-order requires a disposable portal_e2e_ database",
        ));
    }
    let id = |key: &str| {
        args.uuid(key, true)?
            .ok_or_else(|| bad(format!("{key} is required")))
    };
    let mut allowed = vec![
        "accountId",
        "characterId",
        "requestId",
        "action",
        "confirmedName",
        "characterRevision",
    ];
    let (action, accepted_price) = match args.required("action")? {
        "schedule" => (Action::Schedule, None),
        "cancel" => {
            allowed.push("deletionOperationId");
            (
                Action::Cancel {
                    deletion_operation_id: id("deletionOperationId")?,
                },
                None,
            )
        }
        "rename" => {
            allowed.extend(["name", "acceptedPrice"]);
            let price = args
                .required("acceptedPrice")?
                .parse()
                .map_err(|_| bad("acceptedPrice must be a decimal integer"))?;
            (
                Action::Rename {
                    requested_name: args.required("name")?.to_owned(),
                },
                Some(price),
            )
        }
        _ => return Err(bad("action must be schedule, cancel or rename")),
    };
    args.only(&allowed)?;
    let request = Request {
        accepted_price,
        request_id: id("requestId")?,
        character_id: id("characterId")?,
        action,
    };
    let confirmation = services::OwnerConfirmation {
        name: args.required("confirmedName")?.to_owned(),
        revision: args
            .required("characterRevision")?
            .parse()
            .map_err(|_| bad("characterRevision must be a decimal integer"))?,
    };
    let order = Services::new(pool.clone(), services::configured())
        .request_with_owner_confirmation(id("accountId")?, request, confirmation)
        .await
        .map_err(|error| match error {
            CharacterError::BadInput => bad("invalid character service order"),
            CharacterError::Conflict => {
                SeedError::Conflict("character service order conflict".into())
            }
            _ => SeedError::Unavailable("character service order refused"),
        })?;
    Ok(json!({"operationId": order.operation_id}))
}

/// Import the existing schema-validated WorldStore fixture for browser queries.
async fn query_catalog(pool: &PgPool, args: &Args<'_>) -> Result<Value, SeedError> {
    args.only(&[])?;
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(pool)
        .await?;
    if !database.starts_with("portal_e2e_") {
        return Err(bad(
            "query-catalog requires a disposable portal_e2e_ database",
        ));
    }
    let version = seed_query_catalog_fixture(pool, Path::new(QUERY_CATALOG_FIXTURE)).await?;
    Ok(json!({"versionId": version}))
}

// Both E2E launchers set the seed command's working directory to portal-rs.
const QUERY_CATALOG_FIXTURE: &str = "e2e/fixtures/query-catalog";

async fn seed_query_catalog_fixture(pool: &PgPool, root: &Path) -> Result<Uuid, SeedError> {
    use oteryn_world::{ImportMapping, SchemaScope, WorldError, WorldOptions, WorldStore};

    WorldStore::new(pool.clone(), WorldOptions { enabled: true })
        .ensure_directory_with_visibility(
            root,
            "0000000000000000000000000000000000000002",
            [
                ("items", "Item"),
                ("creatures", "Creature"),
                ("loot", "Loot"),
            ]
            .into_iter()
            .map(|(file, kind)| ImportMapping {
                path_glob: format!("content/{file}.json"),
                schema_file: "tools/content-schema/envelope.schema.json".into(),
                kind: kind.into(),
                key_field: "code".into(),
                records_pointer: "/payload".into(),
                schema_scope: SchemaScope::Document,
                hidden_when_true: Vec::new(),
            })
            .collect(),
            &[
                ("Item", "fixture.alpha"),
                ("Item", "fixture.beta"),
                ("Creature", "fixture.rat"),
                ("Creature", "fixture.wolf"),
                ("Loot", "fixture.rat-loot"),
                ("Loot", "fixture.wolf-loot"),
            ],
        )
        .await
        .map_err(|error| match error {
            WorldError::InvalidInput(message) => SeedError::Conflict(message),
            _ => SeedError::Unavailable("query catalog import or publication"),
        })
}

/// A JSON object whose keys are checked against each command's allow-list.
pub(crate) struct Args<'a>(&'a Map<String, Value>);
impl<'a> Args<'a> {
    pub(crate) fn new(input: &'a Value) -> Result<Self, SeedError> {
        input
            .as_object()
            .map(Self)
            .ok_or_else(|| bad("arguments must be a JSON object"))
    }
    pub(crate) fn only(&self, allowed: &[&str]) -> Result<(), SeedError> {
        match self.0.keys().find(|key| !allowed.contains(&key.as_str())) {
            Some(key) => Err(bad(format!("unknown argument {key:?}"))),
            None => Ok(()),
        }
    }
    pub(crate) fn value(&self, key: &str) -> Option<&'a Value> {
        self.0.get(key)
    }
    pub(crate) fn text(&self, key: &str) -> Result<Option<&'a str>, SeedError> {
        match self.value(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => Ok(Some(value)),
            Some(_) => Err(bad(format!("{key} must be a string"))),
        }
    }
    pub(crate) fn required(&self, key: &str) -> Result<&'a str, SeedError> {
        self.text(key)?
            .ok_or_else(|| bad(format!("{key} is required")))
    }
    pub(crate) fn uuid(&self, key: &str, v7: bool) -> Result<Option<Uuid>, SeedError> {
        self.text(key)?
            .map(|raw| {
                let id = Uuid::parse_str(raw).map_err(|_| bad(format!("{key} is not a UUID")))?;
                if id.to_string() != raw
                    || id.get_variant() != uuid::Variant::RFC4122
                    || (v7 && id.get_version_num() != 7)
                    || !(1..=8).contains(&id.get_version_num())
                {
                    return Err(bad(format!(
                        "{key} must be a lower-case RFC 4122 UUID{}",
                        if v7 { "v7" } else { "" }
                    )));
                }
                Ok(id)
            })
            .transpose()
    }
}

pub(crate) fn bounded(key: &str, value: &str, max: usize) -> Result<(), SeedError> {
    if value.trim().is_empty() || value.trim() != value || value.chars().count() > max {
        return Err(bad(format!("{key} must be 1..={max} characters, trimmed")));
    }
    Ok(())
}

async fn account(pool: &PgPool, args: &Args<'_>) -> Result<Value, SeedError> {
    args.only(&[
        "email",
        "password",
        "accountId",
        "locale",
        "verified",
        "role",
    ])?;
    let email = args.required("email")?.to_ascii_lowercase();
    let local = email
        .strip_suffix("@example.invalid")
        .or_else(|| email.strip_suffix("@staging.invalid"))
        .ok_or_else(|| bad("email must end with @example.invalid or @staging.invalid"))?;
    if local.is_empty()
        || email.len() > 254
        || !local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
    {
        return Err(bad("email local part must be [a-z0-9._+-]"));
    }
    let password = args.required("password")?;
    if !oteryn_identity::password::valid(password) {
        return Err(bad("password must be 10..=256 bytes"));
    }
    let locale = args.text("locale")?;
    if !matches!(locale, None | Some("en" | "pl")) {
        return Err(bad("locale must be en or pl"));
    }
    let verified = match args.0.get("verified") {
        None => true,
        Some(Value::Bool(value)) => *value,
        _ => return Err(bad("verified must be a boolean")),
    };
    let role = args.text("role")?;
    if role.is_some() && (!email.ends_with("@staging.invalid") || !verified) {
        return Err(bad("roles require a verified @staging.invalid account"));
    }
    let requested = args.uuid("accountId", true)?;
    if requested == Some(commerce::SEED_ACTOR) {
        return Err(bad("accountId is reserved for the commerce seed actor"));
    }
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    let find_account = || {
        sqlx::query("SELECT id, password_hash, locale, email_verified_at IS NOT NULL AS verified FROM accounts WHERE lower(email)=$1 FOR UPDATE")
            .bind(&email)
    };
    let (id, existing): (Uuid, _) = if let Some(row) =
        find_account().fetch_optional(&mut *tx).await?
    {
        (row.try_get("id")?, Some(row))
    } else {
        let id = requested.unwrap_or_else(Uuid::now_v7);
        let hash = oteryn_identity::password::hash_blocking(password.to_owned())
            .await
            .map_err(|_| SeedError::Unavailable("password hashing"))?;
        let inserted = sqlx::query("INSERT INTO accounts (id, email, email_verified_at, password_hash, status, locale, native_security_generation) VALUES ($1, $2, CASE WHEN $5 THEN now() END, $3, 'active', $4, 1) ON CONFLICT DO NOTHING")
            .bind(id)
            .bind(&email)
            .bind(hash)
            .bind(locale.unwrap_or("en"))
            .bind(verified)
            .execute(&mut *tx)
            .await?;
        if inserted.rows_affected() == 1 {
            (id, None)
        } else {
            // A concurrent insert can win either unique constraint. Read the
            // committed email row before deciding whether this is a conflict.
            let row = find_account()
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| SeedError::Conflict("accountId belongs to another email".into()))?;
            (row.try_get("id")?, Some(row))
        }
    };
    if let Some(row) = &existing {
        if id == commerce::SEED_ACTOR {
            return Err(SeedError::Conflict(
                "email belongs to the commerce seed actor id".into(),
            ));
        }
        if requested.is_some_and(|wanted| wanted != id) {
            return Err(SeedError::Conflict(
                "email belongs to another accountId".into(),
            ));
        }
        if args.0.contains_key("verified") && row.try_get::<bool, _>("verified")? != verified {
            return Err(SeedError::Conflict("account verification differs".into()));
        }
        let hash: String = row.try_get("password_hash")?;
        if !oteryn_identity::password::verify_blocking(password.to_owned(), hash)
            .await
            .map_err(|_| SeedError::Unavailable("password hashing"))?
        {
            return Err(SeedError::Conflict(
                "account exists with a different password".into(),
            ));
        }
        if let Some(locale) = locale
            && row.try_get::<&str, _>("locale")? != locale
        {
            return Err(SeedError::Conflict("account locale differs".into()));
        }
    }
    if let Some(role) = role {
        let role_id: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key=$1 AND built_in")
            .bind(role)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| bad("role must be built in"))?;
        if existing.is_some() {
            let assigned: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM account_roles WHERE account_id=$1 AND role_id=$2)",
            )
            .bind(id)
            .bind(role_id)
            .fetch_one(&mut *tx)
            .await?;
            if !assigned {
                return Err(SeedError::Conflict("account role differs".into()));
            }
        } else {
            sqlx::query("INSERT INTO account_roles(account_id, role_id) VALUES ($1, $2)")
                .bind(id)
                .bind(role_id)
                .execute(&mut *tx)
                .await?;
        }
    }
    let row = sqlx::query("SELECT status, native_security_generation FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(json!({
        "entity": "account",
        "accountId": id.to_string(),
        "email": email,
        "status": row.try_get::<String, _>("status")?,
        "nativeSecurityGeneration": row.try_get::<i64, _>("native_security_generation")?,
    }))
}

async fn world(pool: &PgPool, args: &Args<'_>) -> Result<Value, SeedError> {
    const UNSTORED: [&str; 3] = ["host", "port", "slug"];
    args.only(&["worldId", "name", "region", "host", "port", "slug"])?;
    let id = args
        .uuid("worldId", true)?
        .ok_or_else(|| bad("worldId is required"))?;
    let name = args.required("name")?;
    let region = args.text("region")?.unwrap_or("local");
    bounded("region", region, 96)?;
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    let previous_size = lock_directory_publication(&mut tx).await?;
    if ensure_world(&mut tx, id, name, region).await? {
        check_directory_publication(&mut tx, previous_size).await?;
    }
    tx.commit().await?;
    let not_stored: Vec<&str> = UNSTORED
        .into_iter()
        .filter(|key| args.0.contains_key(*key))
        .collect();
    let mut out = json!({
        "entity": "world",
        "worldId": id.to_string(),
        "name": name,
        "region": region,
    });
    if !not_stored.is_empty()
        && let Some(map) = out.as_object_mut()
    {
        map.insert("notStored".into(), json!(not_stored));
        map.insert("notStoredReason".into(), json!(NOT_STORED_WORLD));
    }
    Ok(out)
}

/// Serialize directory writers before any World or channel row is changed.
pub(crate) async fn lock_directory_publication(
    conn: &mut sqlx::PgConnection,
) -> Result<usize, SeedError> {
    sqlx::query("SELECT id FROM client_directory_epoch WHERE id=1 FOR UPDATE")
        .fetch_one(&mut *conn)
        .await?;
    Ok(oteryn_player_api::public_directory_size(conn).await?)
}

pub(crate) async fn check_directory_publication(
    conn: &mut sqlx::PgConnection,
    previous_size: usize,
) -> Result<(), SeedError> {
    let size = oteryn_player_api::public_directory_size(conn).await?;
    // Permit operators to shrink a legacy oversized directory in several steps.
    if size > oteryn_player_api::MAX_PUBLIC_DIRECTORY_BYTES && size > previous_size {
        return Err(SeedError::Conflict(
            "client directory response size limit reached".into(),
        ));
    }
    Ok(())
}

/// Upsert one `world_status` row; true when the row was inserted or changed.
pub(crate) async fn ensure_world(
    tx: &mut sqlx::PgConnection,
    id: Uuid,
    name: &str,
    region: &str,
) -> Result<bool, SeedError> {
    bounded("name", name, 96)?;
    display_label("name", name, 96)?;
    let full: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT FROM world_status WHERE id=$1)
             AND (SELECT count(*) FROM world_status) >= $2",
    )
    .bind(id)
    .bind(i64::from(oteryn_player_api::MAX_DIRECTORY_WORLDS))
    .fetch_one(&mut *tx)
    .await?;
    if full {
        return Err(SeedError::Conflict(
            "client directory world limit reached".into(),
        ));
    }
    let done = sqlx::query("INSERT INTO world_status (id, name, location) VALUES ($1, $2, $3) ON CONFLICT (id) DO UPDATE SET name=excluded.name, location=excluded.location, updated_at=now() WHERE (world_status.name, world_status.location) IS DISTINCT FROM (excluded.name, excluded.location)")
        .bind(id)
        .bind(name)
        .bind(region)
        .execute(&mut *tx)
        .await?;
    Ok(done.rows_affected() > 0)
}

pub(crate) fn route_world_id(args: &Args<'_>) -> Result<Uuid, SeedError> {
    args.uuid("worldId", true)?
        .ok_or_else(|| bad("worldId is required"))
}

/// A world seeded with `world` and a distinct UUIDv7 channel in it.
async fn scope(
    tx: &mut sqlx::PgConnection,
    args: &Args<'_>,
    world: Uuid,
) -> Result<Uuid, SeedError> {
    let channel = args
        .uuid("channelId", true)?
        .ok_or_else(|| bad("channelId is required"))?;
    if world == channel {
        return Err(bad("channelId must differ from worldId"));
    }
    let known: Option<i32> = sqlx::query_scalar("SELECT 1 FROM world_status WHERE id=$1")
        .bind(world)
        .fetch_optional(&mut *tx)
        .await?;
    if known.is_none() {
        return Err(bad("worldId is not a seeded world"));
    }
    sqlx::query(
        "INSERT INTO game_channels (world_id, channel_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(world)
    .bind(channel)
    .execute(&mut *tx)
    .await?;
    Ok(channel)
}

/// The stored record of one channel, locked for the rest of the transaction.
async fn channel_record(
    tx: &mut sqlx::PgConnection,
    world: Uuid,
    channel: Uuid,
) -> Result<(Value, Option<String>), SeedError> {
    let row = sqlx::query("SELECT native_route_host, native_route_port, native_route_tls_server_name, native_route_version, native_route_revision, native_login_enabled, channel_key FROM game_channels WHERE world_id=$1 AND channel_id=$2 FOR UPDATE")
        .bind(world)
        .bind(channel)
        .fetch_one(&mut *tx)
        .await?;
    let record = json!({
        "worldId": world.to_string(),
        "channelId": channel.to_string(),
        "host": row.try_get::<Option<String>, _>("native_route_host")?,
        "port": row.try_get::<Option<i32>, _>("native_route_port")?,
        "tlsServerName": row.try_get::<Option<String>, _>("native_route_tls_server_name")?,
        "version": row.try_get::<Option<i64>, _>("native_route_version")?,
        "routeRevision": row.try_get::<Option<String>, _>("native_route_revision")?,
        "nativeLoginEnabled": row.try_get::<bool, _>("native_login_enabled")?,
    });
    Ok((record, row.try_get("channel_key")?))
}

fn tagged(entity: &str, mut record: Value) -> Value {
    if let Some(map) = record.as_object_mut() {
        map.insert("entity".into(), json!(entity));
    }
    record
}

async fn channel(pool: &PgPool, args: &Args<'_>) -> Result<Value, SeedError> {
    args.only(&["worldId", "channelId"])?;
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    let world = route_world_id(args)?;
    let channel = scope(&mut tx, args, world).await?;
    let (record, _) = channel_record(&mut tx, world, channel).await?;
    tx.commit().await?;
    Ok(tagged("channel", record))
}

pub(crate) type DirectoryMetadata<'a> = (Option<&'a str>, Option<&'a str>, Option<&'a str>);

pub(crate) fn directory_metadata<'a>(args: &Args<'a>) -> Result<DirectoryMetadata<'a>, SeedError> {
    if ["name", "pvpType", "region"]
        .iter()
        .all(|key| args.0.get(*key) == Some(&Value::Null))
    {
        return Ok((None, None, None));
    }

    let name = args.required("name")?;
    let pvp_type = args.required("pvpType")?;
    let region = args.required("region")?;
    display_label("name", name, 96)?;
    display_label("region", region, 32)?;
    if !matches!(pvp_type, "OPTIONAL_PVP" | "OPEN_PVP") {
        return Err(bad("pvpType must be OPTIONAL_PVP or OPEN_PVP"));
    }
    Ok((Some(name), Some(pvp_type), Some(region)))
}

fn display_label(key: &str, value: &str, max: usize) -> Result<(), SeedError> {
    if !(1..=max).contains(&value.len()) || value.chars().any(char::is_control) {
        return Err(bad(format!(
            "{key} must be 1..={max} bytes with no control characters"
        )));
    }
    Ok(())
}

async fn channel_directory(pool: &PgPool, args: &Args<'_>) -> Result<Value, SeedError> {
    args.only(&["worldId", "channelId", "name", "pvpType", "region"])?;
    let world = route_world_id(args)?;
    let (name, pvp_type, region) = directory_metadata(args)?;
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    let previous_size = lock_directory_publication(&mut tx).await?;
    let channel = scope(&mut tx, args, world).await?;
    sqlx::query("SELECT 1 FROM game_channels WHERE world_id=$1 AND channel_id=$2 FOR UPDATE")
        .bind(world)
        .bind(channel)
        .fetch_one(&mut *tx)
        .await?;
    if write_channel_directory(&mut tx, world, channel, (name, pvp_type, region)).await? {
        check_directory_publication(&mut tx, previous_size).await?;
    }
    tx.commit().await?;
    Ok(tagged(
        "channelDirectory",
        json!({
            "worldId": world.to_string(),
            "channelId": channel.to_string(),
            "name": name,
            "pvpType": pvp_type,
            "region": region,
        }),
    ))
}

pub(crate) async fn write_channel_directory(
    tx: &mut sqlx::PgConnection,
    world: Uuid,
    channel: Uuid,
    (name, pvp_type, region): DirectoryMetadata<'_>,
) -> Result<bool, SeedError> {
    if name.is_some() {
        let full: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS(SELECT FROM game_channels WHERE world_id=$1 AND channel_id=$2 AND directory_name IS NOT NULL)
                 AND (SELECT count(*) FROM game_channels WHERE world_id=$1 AND directory_name IS NOT NULL) >= $3",
        ).bind(world).bind(channel).bind(i64::from(oteryn_player_api::MAX_DIRECTORY_CHANNELS)).fetch_one(&mut *tx).await?;
        if full {
            return Err(SeedError::Conflict(
                "client directory channel limit reached".into(),
            ));
        }
    }
    let changed = sqlx::query(
        "UPDATE game_channels \
         SET directory_name=$3, directory_pvp_type=$4, directory_region=$5 \
         WHERE world_id=$1 AND channel_id=$2 \
           AND (directory_name, directory_pvp_type, directory_region) \
               IS DISTINCT FROM ($3, $4, $5)",
    )
    .bind(world)
    .bind(channel)
    .bind(name)
    .bind(pvp_type)
    .bind(region)
    .execute(&mut *tx)
    .await?;
    Ok(changed.rows_affected() > 0)
}

async fn route(pool: &PgPool, args: &Args<'_>) -> Result<Value, SeedError> {
    args.only(&[
        "worldId",
        "channelId",
        "channelKey",
        "host",
        "port",
        "tlsServerName",
        "version",
        "nativeLoginEnabled",
        "channelKey",
    ])?;
    let world = route_world_id(args)?;
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    admission::lock_route_publication(&mut tx, world).await?;
    let (_, wanted) = ensure_route(&mut tx, args, world).await?;
    tx.commit().await?;
    Ok(tagged("route", wanted))
}

/// Validate and store one route record inside the caller's transaction.
/// Returns the previous record and the stored one; they are equal when the
/// call changed nothing. The caller restricts the accepted keys and holds the
/// World publication lock.
pub(crate) async fn ensure_route(
    tx: &mut sqlx::PgConnection,
    args: &Args<'_>,
    world: Uuid,
) -> Result<(Value, Value), SeedError> {
    let host = args.required("host")?;
    let tls = args.required("tlsServerName")?;
    if !route_names_valid(host, tls) {
        return Err(bad(
            "host must be an IP literal or DNS name and tlsServerName a DNS name",
        ));
    }
    let port = args
        .0
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p > 0)
        .ok_or_else(|| bad("port must be 1..=65535"))?;
    let version = args
        .0
        .get("version")
        .and_then(Value::as_u64)
        .filter(|v| (1..=i64::MAX as u64).contains(v))
        .ok_or_else(|| bad("version must be a positive integer"))?;
    let enabled = match args.0.get("nativeLoginEnabled") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(bad("nativeLoginEnabled must be a boolean")),
    };
    let channel_key = args.text("channelKey")?;
    if channel_key.is_some_and(|key| !admission::channel_key_valid(key)) {
        return Err(bad("channelKey must use the Registry channel key grammar"));
    }
    let channel = scope(&mut *tx, args, world).await?;
    let revision = route_revision(version, world, channel, host, port, tls)
        .map_err(|_| SeedError::Unavailable("route revision"))?;
    let mut wanted = json!({
        "worldId": world.to_string(),
        "channelId": channel.to_string(),
        "host": host,
        "port": port,
        "tlsServerName": tls,
        "version": version,
        "routeRevision": revision,
        "nativeLoginEnabled": enabled,
    });
    let (mut current, stored_key) = channel_record(&mut *tx, world, channel).await?;
    let route_changed = current != wanted;
    if route_changed
        && current["version"]
            .as_u64()
            .is_some_and(|stored| stored >= version)
    {
        return Err(SeedError::Conflict(
            "a route record with this or a higher version exists with other values".into(),
        ));
    }
    if let Some(key) = &stored_key {
        if channel_key.is_some_and(|input| input != key) {
            return Err(SeedError::Conflict(
                "the channel already has a Registry key".into(),
            ));
        }
        current["channelKey"] = json!(key);
    }
    let key = channel_key.or(stored_key.as_deref());
    if let Some(key) = key {
        wanted["channelKey"] = json!(key);
    }
    if current == wanted {
        return Ok((current, wanted));
    }
    sqlx::query("UPDATE game_channels SET native_route_host=$3, native_route_port=$4, native_route_tls_server_name=$5, native_route_version=$6, native_route_revision=$7, native_login_enabled=$8, channel_key=$9, updated_at=now() WHERE world_id=$1 AND channel_id=$2")
        .bind(world)
        .bind(channel)
        .bind(host)
        .bind(i32::from(port))
        .bind(tls)
        .bind(i64::try_from(version).map_err(|_| bad("version is too large"))?)
        .bind(&revision)
        .bind(enabled)
        .bind(key)
        .execute(&mut *tx)
        .await
        .map_err(|error| {
            if error.as_database_error().and_then(|error| error.constraint()) == Some("game_channels_world_key") {
                SeedError::Conflict("channelKey already belongs to a channel in this World".into())
            } else {
                error.into()
            }
        })?;
    Ok((current, wanted))
}

async fn oauth_native_client(pool: &PgPool, args: &Args<'_>) -> Result<Value, SeedError> {
    args.only(&["clientId"])?;
    let id = match args.uuid("clientId", false)? {
        Some(id) => id,
        None => Uuid::parse_str(DEFAULT_NATIVE_CLIENT)
            .map_err(|_| SeedError::Unavailable("default client id"))?,
    };
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    sqlx::query("INSERT INTO oauth_native_clients (client_id, enabled, first_party, public_client, native_ticket) VALUES ($1, true, true, true, true) ON CONFLICT (client_id) DO UPDATE SET enabled=true, first_party=true, public_client=true, native_ticket=true, updated_at=now() WHERE NOT (oauth_native_clients.enabled AND oauth_native_clients.first_party AND oauth_native_clients.public_client AND oauth_native_clients.native_ticket)")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(json!({
        "entity": "oauth-native-client",
        "clientId": id.to_string(),
        "enabled": true,
        "firstParty": true,
        "publicClient": true,
        "nativeTicket": true,
    }))
}

fn hex32(raw: &str) -> Result<[u8; 32], SeedError> {
    let digits = raw.as_bytes();
    if digits.len() != 64 {
        return Err(bad("publicKeyHex must be 64 hex digits"));
    }
    let nibble = |b: u8| match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(bad("publicKeyHex must be 64 hex digits")),
    };
    let mut out = [0u8; 32];
    let (pairs, _) = digits.as_chunks::<2>();
    for (byte, &[high, low]) in out.iter_mut().zip(pairs) {
        *byte = (nibble(high)? << 4) | nibble(low)?;
    }
    Ok(out)
}

async fn signing_trust(
    pool: &PgPool,
    settings: &Settings,
    args: &Args<'_>,
) -> Result<Value, SeedError> {
    args.only(&["issuer", "profile", "purpose", "keyId", "publicKeyHex"])?;
    let issuer = args.text("issuer")?.unwrap_or(keys::ISSUER);
    let profile = args.text("profile")?.unwrap_or(match issuer {
        RECOVERY_ISSUER => RECOVERY_PROFILE,
        _ => keys::PROFILE,
    });
    let purpose = args.required("purpose")?;
    let key_id = args.required("keyId")?;
    check_key_id(key_id)?;
    let key = hex32(args.required("publicKeyHex")?)?;
    let public_key = URL_SAFE_NO_PAD.encode(key);
    let directory = settings
        .witness_directory
        .clone()
        .filter(|dir| dir.is_absolute())
        .ok_or(SeedError::Unavailable(
            "GAME_AUTH_NATIVE_EVIDENCE_HIGH_WATER_DIRECTORY must be an absolute directory",
        ))?;
    match (issuer, profile) {
        (keys::ISSUER, keys::PROFILE) => {
            let registry = PublicTrustRegistry::new(
                pool.clone(),
                keys::Settings {
                    enabled: true,
                    key_purpose: purpose.to_owned(),
                    clock_uncertainty_seconds: 0,
                },
                directory,
            )
            .map_err(trust_error)?;
            registry
                .publish(&keys::PublicKey {
                    key_id: key_id.to_owned(),
                    public_key: public_key.clone(),
                })
                .await
                .map_err(trust_error)?;
        }
        (RECOVERY_ISSUER, RECOVERY_PROFILE) if purpose == RECOVERY_PURPOSE => {
            publish_recovery(pool, &directory, key_id, &public_key).await?;
        }
        (RECOVERY_ISSUER, RECOVERY_PROFILE) => {
            return Err(bad(
                "the recovery profile's purpose is existing_actor_recovery",
            ));
        }
        _ => return Err(bad("unknown issuer/profile pair")),
    }
    let revision: i64 = sqlx::query_scalar("SELECT issuer_revision FROM native_game_signing_trust_profiles WHERE issuer=$1 AND profile=$2 AND key_purpose=$3 ORDER BY profile_version DESC LIMIT 1")
        .bind(issuer)
        .bind(profile)
        .bind(purpose)
        .fetch_one(pool)
        .await?;
    Ok(json!({
        "entity": "signing-trust",
        "issuer": issuer,
        "profile": profile,
        "purpose": purpose,
        "keyId": key_id,
        "publicKey": public_key,
        "issuerRevision": revision,
    }))
}

/// Files of the `signing-custody` directory.
const CUSTODY_FILE: &str = "admission-custody.bin";
const WRAPPING_KEY_FILE: &str = "admission-wrapping.key";
/// Activation waits the §9 overlap at the largest permitted clock uncertainty,
/// so the key is safe for any `PORTAL_NATIVE_ADMISSION_CLOCK_UNCERTAINTY_SECONDS`.
const CUSTODY_CLOCK_UNCERTAINTY: u8 = 5;
/// Bound on the activation wait (the overlap is at most 10 s plus rounding).
const ACTIVATION_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

fn check_key_id(key_id: &str) -> Result<(), SeedError> {
    if !(1..=64).contains(&key_id.len())
        || !key_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(bad("keyId must match [A-Za-z0-9._-]{1,64}"));
    }
    Ok(())
}

#[cfg(unix)]
fn custody_location(
    settings: &Settings,
    args: &Args<'_>,
) -> Result<(PathBuf, PathBuf, keys::Settings), SeedError> {
    let directory = PathBuf::from(args.required("directory")?);
    if !directory.is_absolute() {
        return Err(bad("directory must be an absolute path"));
    }
    let purpose = match (args.text("purpose")?, settings.key_purpose.as_deref()) {
        (Some(given), Some(configured)) if given != configured => {
            return Err(bad(
                "purpose differs from GAME_AUTH_NATIVE_EVIDENCE_FRESH_KEY_PURPOSE",
            ));
        }
        (Some(purpose), _) | (None, Some(purpose)) => purpose.to_owned(),
        (None, None) => return Err(bad("purpose is required")),
    };
    let witness = match &settings.witness_directory {
        Some(dir) if dir.is_absolute() => dir.clone(),
        Some(_) => {
            return Err(SeedError::Unavailable(
                "GAME_AUTH_NATIVE_EVIDENCE_HIGH_WATER_DIRECTORY must be an absolute directory",
            ));
        }
        None => directory.join("witness"),
    };
    let settings = keys::Settings {
        enabled: true,
        key_purpose: purpose,
        clock_uncertainty_seconds: CUSTODY_CLOCK_UNCERTAINTY,
    };
    Ok((directory, witness, settings))
}

#[cfg(unix)]
async fn signing_key(
    pool: &PgPool,
    settings: &Settings,
    args: &Args<'_>,
) -> Result<Value, SeedError> {
    use keys::{AdmissionKeyAction, EncryptedFileStorage, Keyring};
    args.only(&["action", "directory", "purpose", "keyId"])?;
    let action = match args.required("action")? {
        "stage" => AdmissionKeyAction::Stage,
        "activate" => AdmissionKeyAction::Activate,
        "retire" => AdmissionKeyAction::Retire,
        "revoke" => AdmissionKeyAction::Revoke,
        _ => return Err(bad("action must be stage, activate, retire or revoke")),
    };
    let kid = args.required("keyId")?;
    check_key_id(kid)?;
    let kid = kid.to_owned();
    let (directory, witness, key_settings) = custody_location(settings, args)?;
    let deadline = tokio::time::Instant::now() + ACTIVATION_DEADLINE;
    let registry = PublicTrustRegistry::new(pool.clone(), key_settings.clone(), witness)
        .map_err(trust_error)?
        .with_deadline(deadline);
    // Own the custody lock on a blocking worker for the whole operation,
    // including durable file writes. SQL/witness waits share one deadline.
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let storage = EncryptedFileStorage::from_key_file(
            directory.join(CUSTODY_FILE),
            &directory.join(WRAPPING_KEY_FILE),
        )
        .map_err(custody_error)?;
        let purpose = key_settings.key_purpose.clone();
        let mut ring = Keyring::open(key_settings, storage).map_err(custody_error)?;
        let (state, key) = runtime.block_on(activation_stage(
            deadline,
            "signing-key operation timeout",
            async {
                registry
                    .update_admission_key(&mut ring, action, &kid)
                    .await
                    .map_err(|error| match error {
                        keys::KeyError::TooEarly => SeedError::Conflict(
                            "safe key overlap has not elapsed; retry this action later".into(),
                        ),
                        keys::KeyError::Untrusted => SeedError::Conflict(
                            "custody trust is missing, mismatched, or too recent".into(),
                        ),
                        keys::KeyError::InvalidState => SeedError::Conflict(
                            "signing-key custody or trust registry refused this state".into(),
                        ),
                        keys::KeyError::Unavailable(_) => {
                            SeedError::Unavailable("signing-key custody or trust registry")
                        }
                        _ => custody_error(error),
                    })
            },
        ))?;
        Ok(json!({
            "entity": "signing-key",
            "issuer": keys::ISSUER,
            "profile": keys::PROFILE,
            "purpose": purpose,
            "keyId": key.key_id,
            "publicKey": key.public_key,
            "state": state,
        }))
    })
    .await
    .map_err(|_| SeedError::Unavailable("signing-key worker"))?
}

#[cfg(not(unix))]
async fn signing_key(_: &PgPool, _: &Settings, _: &Args<'_>) -> Result<Value, SeedError> {
    Err(SeedError::Unavailable("signing custody needs a Unix host"))
}

/// Ensures T19c issuer custody in `directory` through the `keys` APIs: the
/// wrapping key, the encrypted snapshot with one Active key, and that key's
/// publication in the fresh-admission trust scope. An Active key is reused,
/// never rotated; an interrupted run resumes its Next key.
#[cfg(unix)]
async fn signing_custody(
    pool: &PgPool,
    settings: &Settings,
    args: &Args<'_>,
) -> Result<Value, SeedError> {
    signing_custody_with_budget(pool, settings, args, ACTIVATION_DEADLINE).await
}
#[cfg(unix)]
async fn signing_custody_with_budget(
    pool: &PgPool,
    settings: &Settings,
    args: &Args<'_>,
    budget: std::time::Duration,
) -> Result<Value, SeedError> {
    use keys::{EncryptedFileStorage, KeyState, Keyring, SigningTrust};
    use std::path::Path;
    args.only(&["directory", "purpose", "keyId"])?;
    let (directory, witness, key_settings) = custody_location(settings, args)?;
    let purpose = key_settings.key_purpose.clone();
    let requested = args.text("keyId")?;
    if let Some(key_id) = requested {
        check_key_id(key_id)?;
    }
    private_directory(&directory)?;
    if settings.witness_directory.is_none() {
        private_directory(&witness)?;
    }
    let custody = directory.join(CUSTODY_FILE);
    let wrapping = directory.join(WRAPPING_KEY_FILE);
    let exists = |path: &Path| std::fs::symlink_metadata(path).is_ok();
    if !exists(&wrapping) {
        if exists(&custody) {
            return Err(SeedError::Conflict(
                "custody exists without its wrapping key".into(),
            ));
        }
        EncryptedFileStorage::create_key_file(&wrapping).map_err(custody_error)?;
    }
    let deadline = tokio::time::Instant::now() + budget;
    let registry = PublicTrustRegistry::new(pool.clone(), key_settings.clone(), witness.clone())
        .map_err(trust_error)?
        .with_deadline(deadline);
    // The storage holds the custody lock from here on: one writer at a time.
    let storage =
        EncryptedFileStorage::from_key_file(&custody, &wrapping).map_err(custody_error)?;
    let mut ring = if exists(&custody) {
        Keyring::open(key_settings, storage)
    } else {
        Keyring::create(key_settings, storage)
    }
    .map_err(custody_error)?;
    let published = ring.publication_keys().map_err(custody_error)?;
    let current = match ring.active_key_id() {
        Some(active) => published.iter().find(|k| k.key_id == active),
        None => published
            .iter()
            .find(|k| ring.state(&k.key_id) == Some(KeyState::Next)),
    };
    let key = match current {
        Some(key) if requested.is_some_and(|kid| kid != key.key_id) => {
            return Err(SeedError::Conflict(
                "custody already holds another key id".into(),
            ));
        }
        Some(key) => key.clone(),
        None => {
            let kid = requested.map_or_else(
                || format!("fresh-{}", Uuid::now_v7().simple()),
                str::to_owned,
            );
            ring.generate_next(&kid).map_err(custody_error)?
        }
    };
    activation_stage(deadline, "signing custody publication timeout", async {
        registry.publish(&key).await.map_err(trust_error)
    })
    .await?;
    if ring.state(&key.key_id) != Some(KeyState::Active) {
        loop {
            let snapshot = activation_stage(
                deadline,
                "signing custody activation snapshot timeout",
                async { registry.snapshot().await.map_err(trust_error) },
            )
            .await?;
            let now = activation_stage(
                deadline,
                "signing custody activation clock timeout",
                database_now(pool),
            )
            .await?;
            match ring.activate(&key.key_id, now, &snapshot) {
                Ok(()) => break,
                // Untrusted until the clock passes the (rounded-up) publication
                // second, then too early until the overlap has elapsed.
                Err(keys::KeyError::TooEarly | keys::KeyError::Untrusted) => {
                    activation_stage(
                        deadline,
                        "signing custody activation retry timeout",
                        async {
                            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                            Ok(())
                        },
                    )
                    .await?;
                }
                Err(error) => return Err(custody_error(error)),
            }
        }
    }
    // The §9.2 self-check the issuer runs before signing.
    let snapshot = activation_stage(
        deadline,
        "signing custody validation snapshot timeout",
        async { registry.snapshot().await.map_err(trust_error) },
    )
    .await?;
    let now = activation_stage(
        deadline,
        "signing custody validation clock timeout",
        database_now(pool),
    )
    .await?;
    let trusted = snapshot
        .trusted_key(keys::ISSUER, keys::PROFILE, &purpose, &key.key_id, now)
        .map_err(trust_error)?;
    let expected = URL_SAFE_NO_PAD
        .decode(&key.public_key)
        .map_err(|_| SeedError::Unavailable("signing custody"))?;
    if trusted.is_none_or(|t| t.public_key[..] != expected[..]) {
        return Err(SeedError::Conflict(
            "the trust registry does not trust the custody key".into(),
        ));
    }
    let path = |p: &Path| Value::String(p.to_string_lossy().into_owned());
    let env: Map<String, Value> = [
        (admission::KEY_CUSTODY_FILE, path(&custody)),
        (admission::KEY_WRAPPING_FILE, path(&wrapping)),
        (admission::KEY_PURPOSE, Value::String(purpose.clone())),
        (admission::WITNESS_DIRECTORY, path(&witness)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
    Ok(json!({
        "entity": "signing-custody",
        "issuer": keys::ISSUER,
        "profile": keys::PROFILE,
        "purpose": purpose,
        "keyId": key.key_id,
        "publicKey": key.public_key,
        "state": "active",
        "custodyFile": path(&custody),
        "wrappingKeyFile": path(&wrapping),
        "witnessDirectory": path(&witness),
        "env": env,
    }))
}
#[cfg(not(unix))]
async fn signing_custody(_: &PgPool, _: &Settings, _: &Args<'_>) -> Result<Value, SeedError> {
    Err(SeedError::Unavailable("signing custody needs a Unix host"))
}

/// Creates `dir` (mode 0700) when absent; an existing one must be a real
/// owner-only directory. Ownership is checked again by the custody storage.
#[cfg(unix)]
fn private_directory(dir: &std::path::Path) -> Result<(), SeedError> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let refused = || bad("directory must be an owner-only (0700) directory whose parent exists");
    match std::fs::symlink_metadata(dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => std::fs::DirBuilder::new()
            .mode(0o700)
            .create(dir)
            .map_err(|_| refused()),
        Ok(meta) if meta.is_dir() && meta.mode() & 0o077 == 0 => Ok(()),
        _ => Err(refused()),
    }
}

async fn activation_stage<T>(
    deadline: tokio::time::Instant,
    stage: &'static str,
    future: impl std::future::Future<Output = Result<T, SeedError>>,
) -> Result<T, SeedError> {
    if tokio::time::Instant::now() >= deadline {
        return Err(SeedError::Unavailable(stage));
    }
    let result = tokio::time::timeout_at(deadline, future).await;
    // A ready database error can race the timer (including the registry's
    // server-side timeout). Preserve the stage name when the budget expired.
    if tokio::time::Instant::now() >= deadline {
        return Err(SeedError::Unavailable(stage));
    }
    result.map_err(|_| SeedError::Unavailable(stage))?
}

async fn database_now(pool: &PgPool) -> Result<u64, SeedError> {
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
            .fetch_one(pool)
            .await?;
    u64::try_from(now).map_err(|_| SeedError::Unavailable("database clock"))
}

fn custody_error(error: keys::KeyError) -> SeedError {
    match error {
        keys::KeyError::BadInput => bad("signing custody input refused"),
        keys::KeyError::InvalidState => SeedError::Conflict(
            "custody does not open with this wrapping key and purpose, or holds another state"
                .into(),
        ),
        _ => SeedError::Unavailable(
            "signing custody: files not owner-only, locked by a running issuer, or I/O failed",
        ),
    }
}

fn trust_error(error: keys::KeyError) -> SeedError {
    match error {
        keys::KeyError::BadInput => bad("signing trust input refused"),
        keys::KeyError::InvalidState => SeedError::Conflict(
            "key id or public key already bound differently, or two keys already trusted".into(),
        ),
        _ => SeedError::Unavailable("signing trust registry"),
    }
}

#[cfg(test)]
#[path = "seed_signing_trust_audit05_tests.rs"]
mod signing_trust_audit05_tests;

/// Publish recovery trust through the same validator as the running issuer.
async fn publish_recovery(
    pool: &PgPool,
    directory: &std::path::Path,
    key_id: &str,
    public_key: &str,
) -> Result<(), SeedError> {
    PublicTrustRegistry::new_scoped(
        pool.clone(),
        keys::Settings {
            enabled: true,
            key_purpose: RECOVERY_PURPOSE.to_owned(),
            clock_uncertainty_seconds: 0,
        },
        keys::Scope::Recovery,
        directory.to_path_buf(),
    )
    .map_err(trust_error)?
    .publish(&keys::PublicKey {
        key_id: key_id.to_owned(),
        public_key: public_key.to_owned(),
    })
    .await
    .map_err(trust_error)
}

/// Enrols and confirms TOTP MFA for a seeded account through the identity MFA
/// service, so tests can log in with a second factor. Testing only (see `run_in`).
async fn account_mfa(settings: &Settings, args: &Args<'_>) -> Result<Value, SeedError> {
    use totp_rs::{Algorithm, Builder, Secret};
    args.only(&["accountId", "password", "totpSecret"])?;
    let id = args
        .uuid("accountId", true)?
        .ok_or_else(|| bad("accountId is required"))?;
    let password = args.required("password")?;
    let mfa = settings
        .mfa
        .as_ref()
        .ok_or(SeedError::Unavailable("OTERYN_MFA_KEY is not configured"))?;
    require_unenrolled(mfa, id).await?;
    let supplied = args.text("totpSecret")?;
    let enrollment = if let Some(encoded) = supplied {
        let raw = Secret::try_from_base32(encoded)
            .ok()
            .filter(|raw| raw.as_bytes().len() == 20 && raw.to_base32() == encoded)
            .ok_or_else(|| bad("totpSecret must be canonical Base32 encoding of 20 bytes"))?;
        let secret = raw
            .as_bytes()
            .try_into()
            .map_err(|_| bad("invalid totpSecret length"))?;
        mfa.enroll_with_secret(id, password, secret).await
    } else {
        mfa.enroll(id, password).await
    };
    let enrollment = reconcile_mfa_seed(mfa, id, enrollment)
        .await?
        .ok_or_else(|| bad("accountId is not an active verified account with this password"))?;
    let secret = Secret::try_from_base32(&enrollment.secret)
        .map_err(|_| SeedError::Unavailable("TOTP secret"))?;
    let totp = Builder::new()
        .with_algorithm(Algorithm::SHA1)
        .with_digits(6)
        .with_skew(1)
        .with_step_duration(30)
        .with_secret(secret)
        .build()
        .map_err(|_| SeedError::Unavailable("TOTP secret"))?;
    let recovery_codes = confirm_seed_mfa(mfa, id, password, &totp, unix_seconds()?).await?;
    if supplied.is_some() {
        return Ok(json!({"entity": "account-mfa", "accountId": id.to_string()}));
    }
    Ok(json!({
        "entity": "account-mfa",
        "accountId": id.to_string(),
        "totpSecret": enrollment.secret,
        "algorithm": "SHA1",
        "digits": 6,
        "period": 30,
        "recoveryCodes": recovery_codes,
    }))
}

fn unix_seconds() -> Result<u64, SeedError> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .map_err(|_| SeedError::Unavailable("clock"))
}

async fn confirm_seed_mfa(
    mfa: &Mfa,
    id: Uuid,
    password: &str,
    totp: &totp_rs::Totp,
    started: u64,
) -> Result<Vec<String>, SeedError> {
    // Confirm with the previous step so the current step's code still logs in.
    let previous_code = |now: u64| totp.generate(now.saturating_sub(totp.step())).to_string();
    if let Some(codes) = reconcile_mfa_seed(
        mfa,
        id,
        mfa.confirm(id, password, &previous_code(started)).await,
    )
    .await?
    {
        return Ok(codes);
    }
    // The account lock can delay validation until the previous code expires.
    let retry = unix_seconds()?;
    if retry / totp.step() > started / totp.step()
        && let Some(codes) = reconcile_mfa_seed(
            mfa,
            id,
            mfa.confirm(id, password, &previous_code(retry)).await,
        )
        .await?
    {
        return Ok(codes);
    }
    Err(SeedError::Unavailable(
        "MFA confirmation was refused; retry",
    ))
}

async fn require_unenrolled(mfa: &Mfa, id: Uuid) -> Result<(), SeedError> {
    if mfa.enrolled(id).await? {
        return Err(SeedError::Conflict(
            "MFA is already enrolled; its secret is shown only at enrolment".into(),
        ));
    }
    Ok(())
}

// Another seed can confirm while this command waits to start or confirm. The
// identity transaction has ended, so check the committed state in a fresh read.
async fn reconcile_mfa_seed<T>(
    mfa: &Mfa,
    id: Uuid,
    result: Result<Option<T>, sqlx::Error>,
) -> Result<Option<T>, SeedError> {
    match &result {
        Ok(None) => require_unenrolled(mfa, id).await?,
        Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("40001") => {
            require_unenrolled(mfa, id).await?;
        }
        _ => {}
    }
    Ok(result?)
}

/// Seed argument names of the four interpretation revisions, in wire order.
const CONTEXT: [&str; 4] = [
    "profileRevision",
    "rulesetRevision",
    "contentRevision",
    "starterTemplateRevision",
];

/// Issues the intent that `character-bootstrap-intents/read` serves, through
/// the operator issuer (`oteryn_characters::bootstrap::issue`).
async fn bootstrap_intent(pool: &PgPool, args: &Args<'_>) -> Result<Value, SeedError> {
    let mut allowed = vec![
        "accountId",
        "operationId",
        "targetWorldId",
        "requestedName",
        "requestedSex",
        "requestedVocation",
        "ttlSeconds",
    ];
    allowed.extend(CONTEXT);
    args.only(&allowed)?;
    let account = args
        .uuid("accountId", true)?
        .ok_or_else(|| bad("accountId is required"))?
        .to_string();
    let text = |key: &str| args.required(key).map(str::to_owned);
    let vocationless = oteryn_characters::commands::policy::enabled();
    let ttl_seconds = match args.0.get("ttlSeconds") {
        None => issue::MAX_TTL_SECONDS,
        Some(value) => value
            .as_i64()
            .ok_or_else(|| bad("ttlSeconds must be an integer in 1..=300"))?,
    };
    let input = issue::IssueInput {
        identity_id: account,
        operation_id: text("operationId")?,
        target_world_id: text("targetWorldId")?,
        requested_name: text("requestedName")?,
        requested_sex: text("requestedSex")?,
        requested_vocation: match args.0.get("requestedVocation") {
            None if vocationless => None,
            _ => Some(text("requestedVocation")?),
        },
        vocationless_enabled: vocationless,
        context: issue::Context {
            profile_revision: text(CONTEXT[0])?,
            ruleset_revision: text(CONTEXT[1])?,
            content_revision: text(CONTEXT[2])?,
            starter_template_revision: text(CONTEXT[3])?,
        },
        ttl_seconds,
    };
    // Testing seed only: no actor and no audit row (the operator command requires both).
    let issued = issue::issue(pool, input, issue::Actor::TestingSeed)
        .await
        .map_err(|error| match error {
            issue::IssueError::BadInput(reason) => SeedError::BadInput(reason),
            issue::IssueError::Conflict => {
                SeedError::Conflict("operationId was issued with different input".into())
            }
            issue::IssueError::Unavailable(reason) => SeedError::Unavailable(reason),
            issue::IssueError::Db => SeedError::Unavailable("database"),
        })?;
    Ok(json!({
        "entity": "bootstrap-intent",
        "operationId": issued.operation_id,
        "issuerDecisionId": issued.issuer_decision_id,
        "sourceRevision": issued.source_revision,
        "accountId": issued.account_id,
        "targetWorldId": issued.target_world_id,
        "issuedAtSource": issued.issued_at_source,
        "expiresAtSource": issued.expires_at_source,
        "intentSha256": issued.intent_sha256,
    }))
}

#[path = "seed_commerce.rs"]
mod commerce;

#[cfg(test)]
#[path = "seed_tests.rs"]
mod tests;
