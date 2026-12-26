//! Production composition of the game-facing internal routes that the module
//! crates already implement, for the internal mTLS listener (plan §5.3.1, §6).
//!
//! Each surface keeps its own default-off flag and its own client identity:
//!
//! | routes | flag | identity |
//! |---|---|---|
//! | `character-commands/{pending,read,receipt}` (v1 and v2), `character-commands/world-policy` (v1, also needs `OTERYN_CHARACTER_CREATE_VOCATIONLESS_ENABLED`) | `PORTAL_CHARACTER_COMMANDS_ENABLED` (v1), `PORTAL_CHARACTER_SERVICES_EXCHANGE_ENABLED` (v2) | `PORTAL_CHARACTER_COMMAND_IDENTITIES` |
//! | `game-restore/notice` | `PORTAL_GAME_RESTORE_NOTICE_ENABLED` | `PORTAL_GAME_RESTORE_NOTICE_IDENTITY` |
//! | v2 `character-services/{state,watermark}` | `PORTAL_CHARACTER_SERVICES_PROJECTION_ENABLED` | `PORTAL_CHARACTER_SERVICES_IDENTITY` |
//! | `character-bootstrap-intents/read` | `GAME_AUTH_CHARACTER_BOOTSTRAP_INTENT_ENABLED` | `GAME_AUTH_CHARACTER_BOOTSTRAP_INTENT_MTLS_CLIENT_IDENTITY` |
//! | `premium-snapshots/read` | `PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_ENABLED` | `PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_MTLS_CLIENT_IDENTITY` |
//! | `premium-scroll-grants` | `OTERYN_PREMIUM_SCROLL_GRANTS_ENABLED` with `OTERYN_PREMIUM_ENABLED` | `OTERYN_PREMIUM_SCROLL_GRANTS_IDENTITY` |
//! | `loyalty-snapshots/read` | `PRODUCTS_ENTITLEMENTS_LOYALTY_SNAPSHOT_ENABLED` | `PRODUCTS_ENTITLEMENTS_LOYALTY_SNAPSHOT_MTLS_CLIENT_IDENTITY` |
//! | `profile-b/authority/read` | `PRODUCTS_ENTITLEMENTS_PROFILE_B_AUTHORITY_ENABLED` | `PRODUCTS_ENTITLEMENTS_PROFILE_B_AUTHORITY_MTLS_CLIENT_IDENTITY` |
//! | `profile-b/changes/read` | `PRODUCTS_ENTITLEMENTS_PROFILE_B_CHANGES_ENABLED` | `PRODUCTS_ENTITLEMENTS_PROFILE_B_CHANGES_MTLS_CLIENT_IDENTITY` |
//! | `store/operations/{pending,read,receipt,reconcile}` | `PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED` | `PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY` |
//! | `store/{balance/read,history/read,purchases}` | `PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED` with the delivery flag | `PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY` (one Store identity, store wire contract §4.1) |
//! | v2 `game-public/{character-online-session,world-daily-kills}` and their watermarks | `PORTAL_PUBLIC_PROJECTIONS_ENABLED` with the G-8 family flags | `PORTAL_PUBLIC_PROJECTIONS_SAN` |
//! | v2 `game-public/{character-skills,character-achievements,character-equipment,character-outfit}` and their watermarks (G-4) | `PORTAL_PUBLIC_PROJECTIONS_ENABLED` with `PORTAL_G4_{SKILLS,ACHIEVEMENTS,EQUIPMENT,OUTFIT}_INGEST_ENABLED` | `PORTAL_PUBLIC_PROJECTIONS_SAN` |
//! | `playerdata/journal/{records,cursor}` (G-10) | `PORTAL_PLAYERDATA_G10_INGEST_ENABLED` | `PORTAL_PLAYERDATA_JOURNAL_ITEMS_SAN` |
//! | `playerdata/progress/{record,watermark}` (G-11) | `PORTAL_PLAYERDATA_PROGRESS_INGEST_ENABLED` | `PORTAL_PLAYERDATA_JOURNAL_PROGRESS_SAN` |
//! | `support/enforcement-commands/{stream/read,commands/read,reconcile/read}` | `PORTAL_GAME_ENFORCEMENT_ENABLED` | `PORTAL_GAME_ENFORCEMENT_READER_IDENTITY` |
//! | `support/enforcement-commands/results` | `PORTAL_GAME_ENFORCEMENT_ENABLED` | `PORTAL_GAME_ENFORCEMENT_RESULTS_IDENTITY` |
//! | v2 `support/enforcement-commands/{stream/read,commands/read,reconcile/read}` (IP bans) | `OTERYN_IP_BANS_ENABLED` | `OTERYN_IP_BANS_READER_IDENTITY` |
//! | v2 `support/enforcement-commands/results` (IP bans) | `OTERYN_IP_BANS_ENABLED` | `OTERYN_IP_BANS_RESULTS_IDENTITY` |
//! | `support/character-name-locks/stream/read` | `OTERYN_NAME_LOCK_STREAM_ENABLED` | `OTERYN_NAME_LOCK_STREAM_IDENTITY` |
//!
//! With restore enabled, enforcement results also require the reconciliation
//! participant, a qualified environment, a mounted restore route and dedicated
//! notice, reader and results identities (§6.4, E6).
//! Character commands and both character-service exchanges also require
//! `OTERYN_ENV` `testing` or `preprod`, as the enablement runbook states.
//! So do both journal ingest purposes (T72, G-11 §9 rollout), which also need
//! their source authority and family list (`oteryn_playerdata::journal`).
//! Store purchases require the same, and separately require `APP_ENV` set to
//! `testing` or `preproduction` (unset refuses): a production sale is impossible
//! under the proposed store wire.
//! `PORTAL_CHARACTER_COMMAND_IDENTITIES` is a JSON object keyed by one DNS SAN
//! per Character Authority host, each value `[]`; those identities are bound to
//! the command routes only, so every other route refuses them.
//!
//! Every authentication setting in `oteryn_internal_api::identity_config` takes
//! part in one overlap check; a reused or malformed identity keeps every route
//! here unavailable. Locator-to-node metadata is not an authentication setting.
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{Method, StatusCode},
    middleware::{self, Next},
    response::Response,
    routing::post_service,
};
use base64::Engine;
use oteryn_characters::{bootstrap, commands, create_web, overview, restore, services};
use oteryn_community::families;
use oteryn_core::Environment;
use oteryn_internal_api::{
    canonical::{self, Value},
    guard::{Binding, ConfigError, Identity, IdentityMap},
};
use oteryn_playerdata::{journal, sessions};
use oteryn_store::{delivery, loyalty, premium, premium::profile_b, purchase};
use oteryn_support::sanctions::{enforcement, ip_bans, name_locks};
use sqlx::PgPool;
use std::{collections::BTreeMap, sync::Arc};
use tower::ServiceExt;

pub const CHARACTER_COMMAND_IDENTITIES: &str = "PORTAL_CHARACTER_COMMAND_IDENTITIES";
const RESTORE_IDENTITY: &str = "PORTAL_GAME_RESTORE_NOTICE_IDENTITY";
const SERVICES_IDENTITY: &str = "PORTAL_CHARACTER_SERVICES_IDENTITY";
const BOOTSTRAP_IDENTITY: &str = "GAME_AUTH_CHARACTER_BOOTSTRAP_INTENT_MTLS_CLIENT_IDENTITY";
const PREMIUM_IDENTITY: &str = "PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_MTLS_CLIENT_IDENTITY";
const LOYALTY_IDENTITY: &str = "PRODUCTS_ENTITLEMENTS_LOYALTY_SNAPSHOT_MTLS_CLIENT_IDENTITY";
const STORE_IDENTITY: &str = "PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY";
const PUBLIC_IDENTITY: &str = "PORTAL_PUBLIC_PROJECTIONS_SAN";
/// The stats ingest group, as `oteryn_stats::online::configured_router` binds it.
const PUBLIC_GROUP: &str = "game-public";

const ONLINE_SESSION_PATH: &str = "/internal/v2/game-public/character-online-session";
const WORLD_DAILY_KILLS_PATH: &str = "/internal/v2/game-public/world-daily-kills";
/// Same bound as the community watermark dispatcher; each family guard enforces its own.
const WATERMARK_BUFFER: usize = 4096;

type Values = BTreeMap<String, String>;

/// The guard challenges a peerless request only when the route is configured.
async fn guarded_route_configured(router: &Router, path: &str) -> bool {
    let Ok(probe) = Request::post(path).body(Body::empty()) else {
        return false;
    };
    router
        .clone()
        .oneshot(probe)
        .await
        .is_ok_and(|response| response.status() == StatusCode::UNAUTHORIZED)
}

fn qualified_environment(environment: Environment) -> bool {
    matches!(environment, Environment::Testing | Environment::Preprod)
}

fn qualified_configured_environment(values: &Values) -> bool {
    values
        .get("OTERYN_ENV")
        .and_then(|value| Environment::parse(value).ok())
        .is_some_and(qualified_environment)
}

fn restore_settings(values: &Values, enabled: bool, qualified: bool) -> restore::Settings {
    restore::Settings {
        enabled,
        source_authority: values
            .get("PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY")
            .cloned()
            .unwrap_or_default(),
        // Reopened intents are answerable only where the command routes may run.
        exchange_available: qualified,
        requests_per_minute: values
            .get("PORTAL_GAME_RESTORE_NOTICE_REQUESTS_PER_MINUTE")
            .map_or_else(
                || restore::Settings::default().requests_per_minute,
                |value| value.parse().unwrap_or(0),
            ),
    }
}

fn enforcement_exchange_configured(settings: enforcement::Settings, bindings: &[Binding]) -> bool {
    settings.reader_enabled
        && settings.results_enabled
        && binds_groups(
            bindings,
            [enforcement::READER_GROUP, enforcement::RESULTS_GROUP],
        )
}

fn binds_groups(bindings: &[Binding], groups: [&str; 2]) -> bool {
    groups
        .into_iter()
        .all(|group| bindings.iter().any(|binding| binding.group == group))
}

fn restore_notice_qualified(settings: &restore::Settings, bindings: &[Binding]) -> bool {
    settings.available()
        && settings.exchange_available
        && bindings
            .iter()
            .any(|binding| binding.group == restore::GROUP)
}

fn character_command_settings(
    values: &Values,
    qualified: bool,
    registry: &Result<Vec<Binding>, ConfigError>,
) -> commands::Settings {
    commands::Settings {
        enabled: qualified
            && values
                .get("PORTAL_CHARACTER_COMMANDS_ENABLED")
                .map(String::as_str)
                == Some("true")
            && registry.as_ref().is_ok_and(|bindings| {
                bindings
                    .iter()
                    .any(|binding| binding.group == commands::GROUP)
            }),
        vocationless_enabled: values.get(commands::policy::FLAG).map(String::as_str)
            == Some("true"),
        source_authority: values
            .get("PORTAL_CHARACTER_COMMAND_SOURCE_AUTHORITY")
            .cloned()
            .unwrap_or_default(),
        ..commands::Settings::default()
    }
}

fn receipt_settings(
    values: &Values,
    valid: bool,
    qualified: bool,
    authority: String,
) -> services::Settings {
    let get = |key: &str| values.get(key).cloned();
    let on = |key: &str| values.get(key).map(String::as_str) == Some("true");
    let seconds = |key: &str| get(key).and_then(|value| value.parse::<u16>().ok());
    services::Settings {
        wallet_enabled: on("OTERYN_WALLET_ENABLED"),
        exchange_enabled: valid && qualified && on("PORTAL_CHARACTER_SERVICES_EXCHANGE_ENABLED"),
        command_authority: authority,
        projection_enabled: valid
            && qualified
            && on("PORTAL_CHARACTER_SERVICES_PROJECTION_ENABLED"),
        projection_authority: get("PORTAL_CHARACTER_SERVICES_PROJECTION_AUTHORITY")
            .unwrap_or_default(),
        clock_uncertainty_seconds: seconds("PORTAL_CHARACTER_SERVICES_CLOCK_UNCERTAINTY_SECONDS"),
        freshness_seconds: seconds("PORTAL_CHARACTER_SERVICES_FRESHNESS_SECONDS"),
        ..services::Settings::default()
    }
}
#[test]
fn r7_receipt_wallet_flag() {
    for enabled in [false, true] {
        let values = Values::from([("OTERYN_WALLET_ENABLED".into(), enabled.to_string())]);
        assert_eq!(
            receipt_settings(&values, true, true, String::new()).wallet_enabled,
            enabled
        );
    }
}
/// One startup snapshot of every purpose on the shared internal listener.
pub struct Configuration {
    values: Values,
    registry: Result<Vec<Binding>, ConfigError>,
}
impl Configuration {
    pub(crate) fn parse_env() -> Result<Self, ConfigError> {
        Self::new(
            std::env::vars_os()
                .filter_map(|(key, value)| {
                    Some((key.into_string().ok()?, value.into_string().ok()?))
                })
                .collect(),
        )
    }
    pub fn from_env() -> Result<Self, ConfigError> {
        let config = Self::parse_env()?;
        let qualified = qualified_configured_environment(&config.values);
        let mut exchange = character_command_settings(&config.values, qualified, &config.registry);
        let listener = crate::internal_tls::Config::from_env().is_ok_and(|tls| tls.is_some());
        let bindings = config.registry.as_ref().is_ok_and(|bindings| {
            bindings
                .iter()
                .any(|binding| binding.group == commands::GROUP)
        });
        let service_exchange = receipt_settings(
            &config.values,
            bindings,
            qualified && listener,
            exchange.source_authority.clone(),
        );
        oteryn_web::configure_character_services_exchange(
            service_exchange
                .exchange_ready()
                .then_some(service_exchange.command_authority),
        );
        exchange.enabled &= listener;
        create_web::Settings::configure_exchange(exchange);
        Ok(config)
    }
    pub fn browser_store_settings(
        &self,
        environment: Environment,
        listener_configured: bool,
    ) -> purchase::Settings {
        let mut settings = store_settings(&self.values, environment, true);
        settings.browser_delivery_available = self.registry.is_ok() && listener_configured;
        settings.premium_snapshot_available = listener_configured
            && premium_snapshot_settings(
                &self.values,
                self.registry.as_deref().unwrap_or_default(),
            )
            .enabled;
        settings
    }

    /// Staff refunds of a Store service need the same exchange as the Game routes.
    pub fn staff_store_settings(
        &self,
        environment: Environment,
        listener_configured: bool,
    ) -> purchase::Settings {
        store_settings(
            &self.values,
            environment,
            listener_configured && store_exchange_available(&self.values, self.registry.is_ok()),
        )
    }

    pub fn staff_enforcement_enabled(&self, environment: Environment) -> bool {
        let get = |key: &str| self.values.get(key).cloned();
        let Ok(bindings) = &self.registry else {
            return false;
        };
        let enforcement = enforcement::Settings::from_lookup(get);
        if !enforcement.reader_enabled
            || !enforcement.results_enabled
            || !has_groups(
                bindings,
                &[enforcement::READER_GROUP, enforcement::RESULTS_GROUP],
            )
            || !crate::internal_tls::Config::from_env().is_ok_and(|tls| tls.is_some())
        {
            return false;
        }
        if get("PORTAL_GAME_RESTORE_NOTICE_ENABLED").as_deref() == Some("true") {
            let restore = restore::Settings {
                enabled: true,
                source_authority: get("PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY")
                    .unwrap_or_default(),
                ..restore::Settings::default()
            };
            restore.available()
                && qualified_environment(environment)
                && has_groups(bindings, &[restore::GROUP])
        } else {
            true
        }
    }

    fn new(values: Values) -> Result<Self, ConfigError> {
        validate_store_restore(&values)?;
        let registry = bindings(&values);
        Ok(Self { values, registry })
    }

    pub fn namelock_ready(&self) -> bool {
        let owner = services::configured();
        let projection = receipt_settings(
            &self.values,
            self.identities_valid(),
            qualified_configured_environment(&self.values),
            owner.command_authority.clone(),
        );
        owner.namelock_ready(&projection)
            && self
                .registry
                .as_ref()
                .is_ok_and(|bindings| has_groups(bindings, &[services::PROJECTION_GROUP]))
    }

    pub fn identities_valid(&self) -> bool {
        self.registry.is_ok()
    }

    /// With the catalogue push on, an unusable identity registry refuses startup:
    /// a publisher certificate reaches the publication route and nothing else.
    pub fn refuses_catalog_push(&self) -> bool {
        !self.identities_valid()
            && !matches!(
                oteryn_world::catalog::push::Settings::from_lookup(|key| {
                    self.values.get(key).cloned()
                }),
                Ok(None)
            )
    }
}

pub async fn build(
    pool: PgPool,
    environment: oteryn_core::Environment,
    configuration: Configuration,
) -> Routes {
    let Configuration { values, registry } = configuration;
    let routes = Routes::with_registry(
        pool,
        &values,
        environment,
        registry,
        Some(Arc::new(EnforcementRestore::configured(&values))),
    )
    .await;
    if !routes.identities_valid {
        tracing::error!(
            "internal identity configuration is invalid or reuses an identity; game routes unavailable"
        );
    }
    routes
}

/// Store routes need valid internal identities and a DNS name for the Store peer.
fn store_exchange_available(values: &Values, identities_valid: bool) -> bool {
    identities_valid
        && values
            .get(STORE_IDENTITY)
            .is_some_and(|san| Identity::dns_san(san).is_ok())
}

fn store_settings(
    values: &Values,
    environment: Environment,
    exchange_available: bool,
) -> purchase::Settings {
    let mut settings = purchase::Settings::from_lookup(|key| values.get(key).cloned());
    // Store uses the wire contract's legacy labels for deployment environments.
    settings.environment = match environment {
        Environment::Local => "local",
        Environment::Testing => "testing",
        Environment::Preprod => "preproduction",
        Environment::Production => "production",
    }
    .into();
    settings.delivery_enabled &= exchange_available;
    settings
}

fn premium_snapshot_settings(values: &Values, bindings: &[Binding]) -> premium::http::Settings {
    let mut settings = premium::http::Settings::from_lookup(|key| values.get(key).cloned());
    settings.enabled = settings.valid()
        && bindings
            .iter()
            .any(|binding| binding.group == premium::http::GROUP);
    settings
}

/// A Store-enabled restore must identify the trusted notice source.
fn validate_store_restore(values: &Values) -> Result<(), ConfigError> {
    if values
        .get("PORTAL_GAME_RESTORE_NOTICE_ENABLED")
        .map(String::as_str)
        == Some("true")
        && values
            .get("PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED")
            .map(String::as_str)
            == Some("true")
        && values
            .get("PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY")
            .is_none_or(String::is_empty)
    {
        return Err(ConfigError);
    }
    Ok(())
}

#[derive(Debug)]
struct StoreRestore(delivery::Delivery);

impl restore::StoreReconciliation for StoreRestore {
    fn outstanding_reachable<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        event: uuid::Uuid,
    ) -> restore::ReconciliationAvailabilityFuture<'a> {
        Box::pin(async move {
            self.0
                .outstanding_reachable_in(tx, event)
                .await
                .map_err(|_| restore::Error::Unavailable)
        })
    }

    fn reopen<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        event: uuid::Uuid,
        restored: u64,
        generation: u64,
    ) -> restore::ReopenFuture<'a> {
        Box::pin(async move {
            self.0
                .reopen_in(tx, event, restored, generation)
                .await
                .map_err(|error| match error {
                    delivery::Error::Conflict => restore::Error::Conflict,
                    _ => restore::Error::Unavailable,
                })
        })
    }
}

#[derive(Debug)]
struct EnforcementRestore {
    exchange_enabled: bool,
}

impl EnforcementRestore {
    fn configured(values: &Values) -> Self {
        Self {
            exchange_enabled: values
                .get("PORTAL_GAME_ENFORCEMENT_ENABLED")
                .map(String::as_str)
                == Some("true"),
        }
    }
}

impl restore::EnforcementReconciliation for EnforcementRestore {
    fn reopen<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        event: uuid::Uuid,
        restored: u64,
        generation: u64,
    ) -> restore::ReconciliationCountFuture<'a> {
        Box::pin(async move {
            // Keep the global fence within the A3 range. A paused exchange can
            // continue an older character recovery if no enforcement work is affected.
            if i64::try_from(generation).is_err()
                && (self.exchange_enabled
                    || !sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS (SELECT FROM character_restore_reopens WHERE new_receipt_id IS NULL)",
                    )
                    .fetch_one(&mut **tx)
                    .await?)
            {
                return Err(restore::Error::BadInput);
            }
            let count = enforcement::reopen_in_tx(tx, event, restored, generation)
                .await
                .map_err(restore_error)?;
            u64::try_from(count).map_err(|_| restore::Error::Unavailable)
        })
    }

    fn outstanding<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        event: uuid::Uuid,
    ) -> restore::ReconciliationCountFuture<'a> {
        Box::pin(async move {
            let count = enforcement::outstanding_count_in_tx(tx, event)
                .await
                .map_err(restore_error)?;
            u64::try_from(count).map_err(|_| restore::Error::Unavailable)
        })
    }
}

fn restore_error(error: enforcement::Error) -> restore::Error {
    match error {
        enforcement::Error::Invalid => restore::Error::BadInput,
        enforcement::Error::Conflict => restore::Error::Conflict,
        _ => restore::Error::Unavailable,
    }
}

/// Built routers; `stats` and `families` also answer their own families on the
/// shared v2 watermark path.
pub struct Routes {
    routes: Router,
    diverted: Diverted,
    identities_valid: bool,
    pub enforcement_exchange_available: bool,
}
#[derive(Clone)]
struct Diverted {
    stats: Router,
    families: Router,
    sessions: Router,
    identities: Arc<IdentityMap>,
    community: Router,
}

impl Routes {
    #[cfg(test)]
    pub async fn configured(
        pool: PgPool,
        values: &Values,
        environment: oteryn_core::Environment,
    ) -> Self {
        Self::with_registry(
            pool,
            values,
            environment,
            bindings(values),
            Some(Arc::new(EnforcementRestore::configured(values))),
        )
        .await
    }

    async fn with_registry(
        pool: PgPool,
        values: &Values,
        environment: oteryn_core::Environment,
        registry: Result<Vec<Binding>, ConfigError>,
        enforcement_participant: Option<Arc<dyn restore::EnforcementReconciliation>>,
    ) -> Self {
        let get = |key: &str| values.get(key).cloned();
        let on = |key: &str| values.get(key).map(String::as_str) == Some("true");
        let qualified = qualified_environment(environment);
        let has_dns_binding = |key: &str| {
            values
                .get(key)
                .is_some_and(|san| Identity::dns_san(san).is_ok())
        };
        let command_settings = character_command_settings(values, qualified, &registry);
        let bindings = registry;
        let valid = bindings.is_ok();
        let bindings = bindings.unwrap_or_default();
        // Validated in `bindings`; the empty map refuses every peer.
        let identities = Arc::new(IdentityMap::new(bindings.clone()).unwrap_or_default());

        let service_settings = receipt_settings(
            values,
            valid,
            qualified,
            command_settings.source_authority.clone(),
        );
        let restore_enabled = on("PORTAL_GAME_RESTORE_NOTICE_ENABLED");
        let restore_settings = restore_settings(values, valid && restore_enabled, qualified);
        let mut enforcement_settings = enforcement::Settings::from_lookup(get);
        enforcement_settings.reader_enabled &= valid;
        enforcement_settings.results_enabled &= valid;
        // Restore fences against every committed notice, including when the
        // wire routes are disabled. Only reopened work needs a live exchange.
        let enforcement_exchange = enforcement_participant.map(|participant| {
            let notice = restore_notice_qualified(&restore_settings, &bindings);
            restore::EnforcementExchange {
                participant,
                available: notice
                    && enforcement_exchange_configured(enforcement_settings, &bindings),
                ip_bans_available: notice
                    && ip_bans::enabled(get)
                    && binds_groups(&bindings, [ip_bans::READER_GROUP, ip_bans::RESULTS_GROUP]),
            }
        });
        if restore_enabled {
            enforcement_settings.results_enabled &= enforcement_exchange
                .as_ref()
                .is_some_and(|exchange| exchange.available);
        }
        let store_settings =
            store_settings(values, environment, store_exchange_available(values, valid));
        let store_delivery = delivery::Delivery::new(pool.clone(), store_settings.clone());
        let store_reconciliation = store_delivery.enabled().then(|| {
            Arc::new(StoreRestore(store_delivery.clone())) as Arc<dyn restore::StoreReconciliation>
        });
        let characters = oteryn_web::internal_character_services_router(
            services::Services::new(pool.clone(), service_settings),
            restore_settings,
            store_reconciliation,
            enforcement_exchange,
            command_settings,
            identities.clone(),
        )
        .await;
        // Results on a restore stack need the notice route that reconciles them.
        if restore_enabled && !guarded_route_configured(&characters, restore::PATH).await {
            enforcement_settings.results_enabled = false;
        }

        let bootstrap = bootstrap::router(
            bootstrap::Reader::new(
                pool.clone(),
                bootstrap::Settings {
                    enabled: valid && on("GAME_AUTH_CHARACTER_BOOTSTRAP_INTENT_ENABLED"),
                },
                Arc::new(overview::Accounts(pool.clone())),
            ),
            identities.clone(),
        );

        let accounts = Arc::new(loyalty::stream::http::DatabaseAccounts);
        let premium_settings = premium_snapshot_settings(values, &bindings);
        let premium_snapshot_available = premium_settings.enabled;
        let premium = premium::http::router(
            premium::repository::Ledger::new(
                pool.clone(),
                accounts.clone(),
                premium_settings.enabled,
            ),
            premium_settings,
            identities.clone(),
        );
        let scroll_grants = premium::scroll_grants::router(
            pool.clone(),
            valid && premium::scroll_grants::enabled(get),
            identities.clone(),
        );
        let mut profile_b_settings = profile_b::http::Settings::from_lookup(get);
        profile_b_settings.authority_enabled &= valid;
        profile_b_settings.changes_enabled &= valid;
        let profile_b = profile_b::http::router(
            profile_b::Authority::new(
                pool.clone(),
                accounts.clone(),
                oteryn_store::entitlement_profile_b::authority_source(
                    oteryn_store::entitlement_config::EntitlementLedgerFlags::from_lookup(get),
                ),
                profile_b_settings.authority_valid(),
            ),
            profile_b::Changes::new(pool.clone(), profile_b_settings.changes_valid()),
            profile_b_settings,
            identities.clone(),
        );
        let mut loyalty_settings = loyalty::http::Settings::from_lookup(get);
        loyalty_settings.enabled &= valid;
        let loyalty = loyalty::http::router(
            loyalty::Ledger::new(pool.clone(), accounts, loyalty_settings.enabled),
            loyalty_settings,
            identities.clone(),
        );

        let mut purchase_settings = store_settings.clone();
        purchase_settings.premium_snapshot_available = premium_snapshot_available;
        purchase_settings.purchase_enabled &= qualified
            && matches!(
                values.get("APP_ENV").map(String::as_str),
                Some("testing" | "preproduction")
            );
        // As for delivery, the factory adds the shared Store identity itself.
        let purchase_others = bindings
            .iter()
            .filter(|binding| binding.group != purchase::http::GROUP)
            .cloned()
            .collect();
        let purchase = purchase::http::router_with_native(
            purchase::database(
                pool.clone(),
                purchase_settings,
                on("OTERYN_PREMIUM_ENABLED"),
            ),
            purchase_others,
            on("OTERYN_COINS_V2_WIRE"),
            crate::coin_purchases::NativeIntentAuth::new(
                pool.clone(),
                get("PORTAL_OAUTH_CONFIG")
                    .and_then(|raw| serde_json::from_str(&raw).ok())
                    .unwrap_or_default(),
            ),
        )
        .await;
        // The factory adds the Store identity itself and refuses any other in its group.
        let others = bindings
            .into_iter()
            .filter(|binding| binding.group != delivery::http::GROUP)
            .collect();
        let delivery = delivery::http::router(store_delivery, others);

        let mut sessions_settings = sessions::Settings::from_lookup(get);
        // Journal guards require an identity that this listener can derive.
        let sessions_available = valid && qualified && has_dns_binding(sessions::IDENTITY);
        sessions_settings.ingest &= sessions_available;
        sessions_settings.commands &= sessions_available;
        let sessions = sessions::router(pool.clone(), sessions_settings, identities.clone());
        let mut replay_commands = Router::new();
        for path in sessions::COMMANDS {
            replay_commands = replay_commands.route(path, post_service(sessions.clone()));
        }
        let mut journal_settings = journal::Settings::from_lookup(get);
        journal_settings.items_ingest &=
            valid && qualified && has_dns_binding(journal::ITEMS_IDENTITY);
        journal_settings.progress_ingest &=
            valid && qualified && has_dns_binding(journal::PROGRESS_IDENTITY);
        let journal =
            journal::configured_router(pool.clone(), &journal_settings, identities.clone());

        let enforcement =
            enforcement::router(pool.clone(), enforcement_settings, identities.clone());
        let enforcement_exchange_available =
            guarded_route_configured(&enforcement, enforcement::COMMAND_PATH).await
                && guarded_route_configured(&enforcement, enforcement::RESULTS_PATH).await;
        let ip_bans = ip_bans::router(
            pool.clone(),
            valid && ip_bans::enabled(get),
            identities.clone(),
        );
        let name_locks = name_locks::router(
            pool.clone(),
            valid && name_locks::enabled(get),
            identities.clone(),
        );
        // G-4 character families: ingest only on this listener; the T24
        // prerequisite and APP_ENV are checked in `ingest_config`.
        let mut g4 = families::ingest_config(get);
        g4.skills &= valid && qualified;
        g4.achievements &= valid && qualified;
        g4.equipment &= valid && qualified;
        g4.outfit &= valid && qualified;
        let g4 = families::ingest_router(pool.clone(), identities.clone(), g4);
        let mut character_families = Router::new();
        for family in families::Family::ALL {
            character_families = character_families.route(
                &format!("/internal/v2/game-public/{}", family.path()),
                post_service(g4.clone()),
            );
        }

        let stats = oteryn_stats::online::router(
            pool.clone(),
            identities.clone(),
            oteryn_stats::online::Config {
                enabled: valid
                    && qualified
                    && on("PORTAL_PUBLIC_PROJECTIONS_ENABLED")
                    && matches!(
                        values.get("APP_ENV").map(String::as_str),
                        Some("testing" | "preproduction")
                    ),
                intervals_enabled: on("PORTAL_STATS_ONLINE_INTERVALS_ENABLED"),
                world_totals_enabled: on("PORTAL_STATS_WORLD_TOTALS_ENABLED"),
                owner_rankings_enabled: false,
                source_authority: get("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY").unwrap_or_default(),
            },
        );
        // The shared v2 watermark path is already served by the community
        // dispatcher; `mount` diverts the stats families to this router.
        let online = Router::new()
            .route(ONLINE_SESSION_PATH, post_service(stats.clone()))
            .route(WORLD_DAILY_KILLS_PATH, post_service(stats.clone()));

        Self {
            routes: characters
                .merge(bootstrap)
                .merge(premium)
                .merge(loyalty)
                .merge(profile_b)
                .merge(delivery)
                // The pinned ingress handles Bazaar routes when its runtime is enabled.
                .merge(oteryn_internal_api::bazaar::router())
                .merge(journal)
                .merge(replay_commands)
                .merge(purchase)
                .merge(enforcement)
                .merge(ip_bans)
                .merge(name_locks)
                .merge(scroll_grants)
                .merge(online)
                .merge(character_families),
            diverted: Diverted {
                stats,
                families: g4,
                sessions,
                identities,
                community: oteryn_community::v2_watermark::configured_router(pool.clone()),
            },
            identities_valid: valid,
            enforcement_exchange_available,
        }
    }

    pub fn mount(self, app: Router) -> Router {
        let valid = self.identities_valid;
        app.merge(self.routes)
            .layer(middleware::from_fn_with_state(self.diverted, watermark))
            .layer(middleware::from_fn(
                move |mut request: Request, next: Next| async move {
                    if !valid && request.uri().path().starts_with("/internal/") {
                        request.extensions_mut().insert(
                            oteryn_internal_api::guard::VerifiedClient::invalid_configuration(),
                        );
                    }
                    next.run(request).await
                },
            ))
    }
}

fn has_groups(bindings: &[Binding], groups: &[&str]) -> bool {
    groups
        .iter()
        .all(|group| bindings.iter().any(|binding| binding.group == *group))
}

/// Bindings for the shared authentication configuration schema. Dedicated settings
/// get their route group; other authentication purposes retain their setting name
/// and participate in overlap checks without reaching any route here.
fn bindings(values: &Values) -> Result<Vec<Binding>, ConfigError> {
    let analytics_ingest = values
        .get("OTERYN_ADMIN_ANALYTICS_INGEST")
        .is_some_and(|value| value == "true");
    let host_lifecycle = values
        .get("OTERYN_ADMIN_HOST_LIFECYCLE_ENABLED")
        .is_some_and(|value| value == "true");
    let mut bindings = Vec::new();
    use oteryn_internal_api::identity_config;
    let locator_enabled =
        identity_config::locator_enabled(|name| values.get(name).map(String::as_str));
    for (key, raw) in values {
        if identity_config::shape(key.as_str(), locator_enabled)
            == Some(identity_config::Shape::Map)
        {
            let Value::Object(members) =
                canonical::decode(raw.as_bytes(), 131072, 4).map_err(|_| ConfigError)?
            else {
                return Err(ConfigError);
            };
            let own = key == CHARACTER_COMMAND_IDENTITIES;
            for (san, value) in members {
                if own && (!dns_name(&san) || !matches!(value, Value::Array(ref a) if a.is_empty()))
                {
                    return Err(ConfigError);
                }
                bindings.push(Binding {
                    identity: Identity::san(&san)?,
                    group: if own {
                        commands::GROUP.into()
                    } else {
                        key.clone()
                    },
                });
            }
        } else if identity_config::shape(key.as_str(), locator_enabled)
            == Some(identity_config::Shape::Single)
        {
            let group = match key.as_str() {
                RESTORE_IDENTITY => restore::GROUP,
                SERVICES_IDENTITY => services::PROJECTION_GROUP,
                BOOTSTRAP_IDENTITY => bootstrap::GROUP,
                PREMIUM_IDENTITY => premium::http::GROUP,
                premium::scroll_grants::IDENTITY => premium::scroll_grants::GROUP,
                LOYALTY_IDENTITY => loyalty::http::GROUP,
                profile_b::http::AUTHORITY_IDENTITY => profile_b::http::AUTHORITY_GROUP,
                profile_b::http::CHANGES_IDENTITY => profile_b::http::CHANGES_GROUP,
                STORE_IDENTITY => delivery::http::GROUP,
                PUBLIC_IDENTITY => PUBLIC_GROUP,
                sessions::IDENTITY => sessions::GROUP,
                journal::ITEMS_IDENTITY => journal::ITEMS_GROUP,
                journal::PROGRESS_IDENTITY => journal::PROGRESS_GROUP,
                enforcement::READER_IDENTITY => enforcement::READER_GROUP,
                enforcement::RESULTS_IDENTITY => enforcement::RESULTS_GROUP,
                ip_bans::READER_IDENTITY => ip_bans::READER_GROUP,
                ip_bans::RESULTS_IDENTITY => ip_bans::RESULTS_GROUP,
                name_locks::IDENTITY => name_locks::GROUP,
                other => other,
            };
            let dns_only = group.starts_with("support-enforcement-")
                || group.starts_with("support-ip-ban-")
                || group == name_locks::GROUP
                || group == premium::scroll_grants::GROUP;
            if dns_only && !dns_name(raw) {
                return Err(ConfigError);
            }
            // Keep valid analytics SANs reserved for overlap checks even with ingest off.
            let identity = match Identity::san(raw) {
                Err(_) if key == "OTERYN_ADMIN_ANALYTICS_PEER_SAN" && !analytics_ingest => continue,
                Err(_) if key == "OTERYN_ADMIN_HOST_LIFECYCLE_RELAY_SAN" && !host_lifecycle => {
                    continue;
                }
                identity => identity?,
            };
            bindings.push(Binding {
                identity,
                group: group.into(),
            });
        }
    }
    if let Some(raw) = values.get("PORTAL_ADMIN_CONTROL_AGENTS_JSON") {
        let agents: serde_json::Value = serde_json::from_str(raw).map_err(|_| ConfigError)?;
        for agent in agents.as_array().ok_or(ConfigError)? {
            let identity = agent
                .get("identity")
                .and_then(serde_json::Value::as_object)
                .ok_or(ConfigError)?;
            if identity.len() != 1 {
                return Err(ConfigError);
            }
            let identity = if let Some(san) = identity.get("san") {
                Identity::san(san.as_str().ok_or(ConfigError)?)?
            } else if let Some(spki) = identity.get("spki") {
                Identity::spki_sha256(
                    base64::engine::general_purpose::URL_SAFE_NO_PAD
                        .decode(spki.as_str().ok_or(ConfigError)?)
                        .map_err(|_| ConfigError)?
                        .try_into()
                        .map_err(|_| ConfigError)?,
                )
            } else {
                return Err(ConfigError);
            };
            bindings.push(Binding {
                identity,
                group: "admin-control".into(),
            });
        }
    }
    // Catalogue publishers take part in the overlap check, so no publisher
    // certificate also reaches another internal route, or the reverse.
    if let Some(push) =
        oteryn_world::catalog::push::Settings::from_lookup(|key| values.get(key).cloned())
            .map_err(|_| ConfigError)?
    {
        // Evidence peers authenticate through their own map. They are compared
        // only here, so the other routes are unchanged without the push.
        if let Some(raw) = values.get("PORTAL_ADMIN_CONTROL_EVIDENCE_PEERS_JSON") {
            let peers: Vec<serde_json::Value> =
                serde_json::from_str(raw).map_err(|_| ConfigError)?;
            for peer in peers {
                let san = peer.get("san").and_then(serde_json::Value::as_str);
                let identity = Identity::san(san.ok_or(ConfigError)?)?;
                if push.publishers().iter().any(|p| p.identity() == identity) {
                    return Err(ConfigError);
                }
            }
        }
        bindings.extend(push.publishers().iter().map(|publisher| Binding {
            identity: publisher.identity(),
            group: oteryn_world::catalog::push::GROUP.into(),
        }));
    }
    IdentityMap::new(bindings.clone())?;
    Ok(bindings)
}

/// The internal listener reads only the leaf certificate's DNS SAN.
fn dns_name(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

#[derive(serde::Deserialize)]
struct Peek {
    family: Option<String>,
}

/// Sends a v2 watermark of a G-8 statistics family to the stats router and one of
/// a G-4 character family to the families router; every other request, including
/// other families, continues unchanged.
async fn watermark(State(diverted): State<Diverted>, request: Request, next: Next) -> Response {
    if request.method() == Method::POST && request.uri().path() == sessions::RECORDS {
        let peer = request
            .extensions()
            .get::<oteryn_internal_api::guard::VerifiedClient>();
        // Select by configured purpose even when its route is disabled.
        if peer.is_some_and(|peer| {
            diverted
                .identities
                .peer_in_group(peer, journal::ITEMS_GROUP)
        }) {
            return next.run(request).await;
        }
        let sessions_peer =
            peer.is_some_and(|peer| diverted.identities.peer_in_group(peer, sessions::GROUP));
        if sessions_peer
            || oteryn_community::v2_watermark::probe(
                &diverted.sessions,
                oteryn_community::v2_watermark::probe_request(&request),
            )
            .await
            .status()
                == StatusCode::UNAUTHORIZED
        {
            return match diverted.sessions.oneshot(request).await {
                Ok(response) => response,
                Err(never) => match never {},
            };
        }
        return next.run(request).await;
    }
    if request.method() != Method::POST
        || request.uri().path() != oteryn_community::v2_watermark::PATH
    {
        return next.run(request).await;
    }
    if let Some(response) = oteryn_community::v2_watermark::admission(
        &[
            diverted.stats.clone(),
            diverted.families.clone(),
            diverted.community.clone(),
        ],
        oteryn_community::v2_watermark::probe_request(&request),
    )
    .await
    {
        return response;
    }
    let (parts, body) = request.into_parts();
    let Ok(bytes) = to_bytes(body, WATERMARK_BUFFER).await else {
        return oteryn_community::v2_watermark::dispatch_failure(StatusCode::BAD_REQUEST);
    };
    let family = serde_json::from_slice::<Peek>(&bytes)
        .ok()
        .and_then(|peek| peek.family);
    let request = Request::from_parts(parts, Body::from(bytes));
    let statistics = [
        oteryn_stats::online::Family::CharacterOnlineSessions,
        oteryn_stats::online::Family::WorldDailyKills,
    ];
    let target = if statistics
        .iter()
        .any(|known| family.as_deref() == Some(known.name()))
    {
        diverted.stats
    } else if family
        .as_deref()
        .and_then(families::Family::from_name)
        .is_some()
    {
        diverted.families
    } else {
        return next.run(request).await;
    };
    match target.oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

#[tokio::test]
async fn enforcement_results_require_a_qualified_restore_adapter()
-> Result<(), Box<dyn std::error::Error>> {
    let notice_peer = "restore.oteryn.internal";
    let results_peer = "enforcement-results.oteryn.internal";
    let values: Values = [
        ("PORTAL_GAME_RESTORE_NOTICE_ENABLED", "true"),
        ("PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY", "oteryn-game"),
        (RESTORE_IDENTITY, notice_peer),
        ("PORTAL_GAME_ENFORCEMENT_ENABLED", "true"),
        (
            enforcement::READER_IDENTITY,
            "enforcement-reader.oteryn.internal",
        ),
        (enforcement::RESULTS_IDENTITY, results_peer),
    ]
    .into_iter()
    .map(|(key, value)| (key.into(), value.into()))
    .collect();
    let pool = sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let status = |app: Router, path, san| async move {
        let client = oteryn_internal_api::guard::VerifiedClient::from_verified_tls13_http11(
            Identity::san(san)?,
        );
        let mut request = Request::post(path)
            .header("content-type", "application/json")
            .body(Body::from("["))?;
        request.extensions_mut().insert(client);
        Ok::<_, Box<dyn std::error::Error>>(app.oneshot(request).await?.status())
    };
    use oteryn_core::Environment::{Production, Testing};
    let adapter: Arc<dyn restore::EnforcementReconciliation> =
        Arc::new(EnforcementRestore::configured(&values));
    for (environment, adapter, expected) in [
        (Testing, Some(adapter.clone()), StatusCode::BAD_REQUEST),
        (
            Production,
            Some(adapter.clone()),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (Testing, None, StatusCode::SERVICE_UNAVAILABLE),
    ] {
        // The test hook exercises composition through both real guards.
        // Malformed bodies stop before either service reaches storage.
        let app = Routes::with_registry(
            pool.clone(),
            &values,
            environment,
            bindings(&values),
            adapter,
        )
        .await
        .mount(Router::new());
        assert_eq!(
            status(app.clone(), restore::PATH, notice_peer).await?,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            status(app, enforcement::RESULTS_PATH, results_peer).await?,
            expected
        );
    }
    Ok(())
}

#[tokio::test]
async fn restore_notice_rejects_generations_outside_a3_range()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("support_restore_{}", uuid::Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search_path = schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |connection, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search_path)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    let peer = "restore.oteryn.internal";
    let max = i64::MAX as u64;
    for (exchange_enabled, restored, next, expected, count) in [
        (true, max - 1, max + 1, StatusCode::BAD_REQUEST, 0),
        (false, max + 1, max + 2, StatusCode::BAD_REQUEST, 0),
        (false, max - 1, max, StatusCode::OK, 1),
    ] {
        let values = [
            ("PORTAL_GAME_RESTORE_NOTICE_ENABLED", "true"),
            ("PORTAL_GAME_RESTORE_NOTICE_SOURCE_AUTHORITY", "oteryn-game"),
            (RESTORE_IDENTITY, peer),
            (
                enforcement::READER_IDENTITY,
                "enforcement-reader.oteryn.internal",
            ),
            (
                enforcement::RESULTS_IDENTITY,
                "enforcement-results.oteryn.internal",
            ),
            (
                "PORTAL_GAME_ENFORCEMENT_ENABLED",
                if exchange_enabled { "true" } else { "false" },
            ),
        ]
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect();
        let app = Routes::configured(pool.clone(), &values, Environment::Testing)
            .await
            .mount(Router::new());
        let event = uuid::Uuid::now_v7();
        let body = format!(
            r#"{{"contract_version":1,"operation":"PublishGameRestoreNoticeV1","source_authority":"oteryn-game","restore_event_id":"{event}","restored_generation":"{restored}","new_recovery_generation":"{next}","restore_point":"1","backup_label":"fixture"}}"#
        );
        let mut request = Request::post(restore::PATH)
            .header("content-type", "application/json")
            .body(Body::from(body))?;
        request.extensions_mut().insert(
            oteryn_internal_api::guard::VerifiedClient::from_verified_tls13_http11(Identity::san(
                peer,
            )?),
        );
        assert_eq!(
            app.oneshot(request).await?.status(),
            expected,
            "exchange enabled: {exchange_enabled}"
        );
        for sql in [
            "SELECT count(*) FROM character_restore_notices",
            "SELECT count(*) FROM support_enforcement_restore_events",
        ] {
            assert_eq!(
                sqlx::query_scalar::<_, i64>(sql).fetch_one(&pool).await?,
                count
            );
        }
    }
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}

#[cfg(test)]
pub(super) const CHARACTER_CREATION_TEST_EXCHANGE: [(&str, &str); 3] = [
    (
        "OTERYN_CHARACTER_COMMAND_SOURCE_AUTHORITY",
        "oteryn:character-authority:primary",
    ),
    (
        "PORTAL_CHARACTER_COMMAND_SOURCE_AUTHORITY",
        "oteryn:character-authority:primary",
    ),
    (
        CHARACTER_COMMAND_IDENTITIES,
        r#"{"character-authority.example.invalid":[]}"#,
    ),
];

#[test]
fn a_shared_publisher_identity_refuses_startup() -> Result<(), ConfigError> {
    let configuration = |push: &str, evidence: &str| {
        let publishers = r#"[{"publisher_id":"one","san":"game-content.test","worlds":["019ad000-0000-7000-8000-000000000001"],"authority_epoch":"native-epoch-1","ruleset_id":"oteryn:ruleset.reference_v1","content_profile_id":"oteryn:profile.reference_v1"}]"#;
        let peers = format!(r#"[{{"environment":"test","san":"{evidence}"}}]"#);
        Configuration::new(
            [
                ("OTERYN_ENV", "testing"),
                ("APP_ENV", "testing"),
                ("OTERYN_WORLD_CATALOG_PUSH_ENABLED", push),
                ("OTERYN_WORLD_CATALOG_PUBLISHERS", publishers),
                (
                    "OTERYN_WORLD_CATALOG_PRIMARY_WORLD",
                    "019ad000-0000-7000-8000-000000000001",
                ),
                ("PORTAL_ADMIN_CONTROL_EVIDENCE_PEERS_JSON", &peers),
            ]
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect(),
        )
    };
    let apart = configuration("true", "evidence.test")?;
    assert!(apart.identities_valid());
    assert!(!apart.refuses_catalog_push());
    let shared = configuration("true", "game-content.test")?;
    assert!(!shared.identities_valid());
    assert!(shared.refuses_catalog_push());
    let off = configuration("false", "game-content.test")?;
    assert!(off.identities_valid());
    assert!(!off.refuses_catalog_push());
    Ok(())
}

#[tokio::test]
async fn browser_character_creation_follows_exchange_readiness()
-> Result<(), Box<dyn std::error::Error>> {
    use oteryn_characters::create_web::{BrowserContext, configured_router};
    use std::{env, process::Command};

    const TEST: &str = "game_routes::browser_character_creation_follows_exchange_readiness";
    const EXPECT_READY: &str = "OTERYN_TEST_CREATE_EXCHANGE_READY";
    if let Ok(expected) = env::var(EXPECT_READY) {
        let _config = Configuration::from_env()?;
        let ready = expected == "true";
        let mut registry = oteryn_ui::Registry::default();
        oteryn_characters::navigation::register(&mut registry);
        let chrome = registry.chrome("en", "/en/", oteryn_ui::Account::Anonymous);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
        let app: Router = configured_router(pool, |(), _| async { Ok(BrowserContext::default()) });
        let status = app
            .layer(axum::Extension(()))
            .oneshot(Request::get("/en/account/characters/new").body(Body::empty())?)
            .await?
            .status();
        let database = browser_creation_submissions().await?;
        assert_eq!(
            (chrome.link("create-character").is_some(), status),
            (
                ready,
                if ready {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::NOT_FOUND
                }
            ),
        );
        if let Some((first, retry, count)) = database {
            let status = if ready {
                StatusCode::FOUND
            } else {
                StatusCode::NOT_FOUND
            };
            assert_eq!((first, retry, count), (status, status, i64::from(ready)));
        }
        return Ok(());
    }

    let defaults = [
        ("OTERYN_ENV", "testing"),
        ("OTERYN_INTERNAL_TLS_BIND", "127.0.0.1:0"),
        ("OTERYN_INTERNAL_TLS_CERT_FILE", "test-cert.pem"),
        ("OTERYN_INTERNAL_TLS_KEY_FILE", "test-key.pem"),
        ("OTERYN_INTERNAL_TLS_CLIENT_CA_FILE", "test-ca.pem"),
        ("OTERYN_CHARACTER_CREATE_WEB_ENABLED", "true"),
        ("OTERYN_CHARACTER_COMMANDS_ENABLED", "true"),
        ("OTERYN_CHARACTER_COMMAND_CREATE_ENABLED", "true"),
        ("PORTAL_CHARACTER_COMMANDS_ENABLED", "true"),
    ];
    for (key, value, ready) in [
        ("OTERYN_ENV", Some("production"), false),
        ("PORTAL_CHARACTER_COMMANDS_ENABLED", None, false),
        (
            "PORTAL_CHARACTER_COMMAND_SOURCE_AUTHORITY",
            Some("wrong-source"),
            false,
        ),
        ("OTERYN_CHARACTER_COMMAND_SOURCE_AUTHORITY", None, false),
        (CHARACTER_COMMAND_IDENTITIES, None, false),
        (CHARACTER_COMMAND_IDENTITIES, Some("{}"), false),
        (
            CHARACTER_COMMAND_IDENTITIES,
            Some(r#"{"character-authority.example.invalid":["scope"]}"#),
            false,
        ),
        (
            RESTORE_IDENTITY,
            Some("character-authority.example.invalid"),
            false,
        ),
        ("OTERYN_INTERNAL_TLS_BIND", None, false),
        ("OTERYN_ENV", Some("testing"), true),
        ("OTERYN_ENV", Some("preprod"), true),
    ] {
        let mut child = Command::new(env::current_exe()?);
        child
            .args(["--exact", TEST])
            .env_clear()
            .envs(defaults)
            .envs(CHARACTER_CREATION_TEST_EXCHANGE)
            .env(EXPECT_READY, ready.to_string());
        match value {
            Some(value) => child.env(key, value),
            None => child.env_remove(key),
        };
        if let Some(database) = env::var_os("PORTAL_TEST_DATABASE_URL") {
            child.env("PORTAL_TEST_DATABASE_URL", database);
        }
        let output = child.output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed;"),
            "{key}={value:?}\n{stdout}",
        );
    }
    Ok(())
}

#[cfg(test)]
async fn browser_creation_submissions()
-> Result<Option<(StatusCode, StatusCode, i64)>, Box<dyn std::error::Error>> {
    use oteryn_characters::create_web::{BrowserContext, configured_router};
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!(
            "SKIPPED PostgreSQL character creation assertions: PORTAL_TEST_DATABASE_URL is unset"
        );
        return Ok(None);
    };
    let admin = PgPool::connect(&url).await?;
    let schema = format!("create_gate_{}", oteryn_core::new_id().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let pool = PgPoolOptions::new()
        .connect_with(
            url.parse::<PgConnectOptions>()?
                .options([("search_path", schema.as_str())]),
        )
        .await?;
    for migration in [
        include_str!("../../../migrations/20261105144852_t02_web_sessions.sql"),
        include_str!("../../../migrations/20261105155256_t03_accounts.sql"),
        include_str!("../../../migrations/20261105220209_accounts_native_security_generation.sql"),
        include_str!("../../../migrations/20261105160001_t22_character_commands.sql"),
        include_str!("../../../migrations/20261105190000_t25_world_registry.sql"),
        include_str!("../../../migrations/20261105220231_t22c_creation_policy.sql"),
        include_str!("../../../migrations/20261125100001_gap01_create_requests_by_account.sql"),
    ] {
        sqlx::raw_sql(migration).execute(&pool).await?;
    }
    sqlx::query("ALTER TABLE web_sessions ADD COLUMN authorization_generation bigint")
        .execute(&pool)
        .await?;
    let account = oteryn_core::new_id();
    let world = oteryn_core::new_id();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES ($1,'create@example.invalid','test-only','active','en')")
        .bind(account).execute(&pool).await?;
    sqlx::query("INSERT INTO world_status(id,name) VALUES ($1,'Creation Test World')")
        .bind(world)
        .execute(&pool)
        .await?;
    let csrf = "a".repeat(64);
    let session_hash = [1_u8; 32];
    sqlx::query(
        "INSERT INTO web_sessions
            (id_hash, account_id, authorization_generation, csrf_token, user_agent_summary,
             idle_expires_at, absolute_expires_at)
         SELECT $1, id, native_security_generation, $2, 'test',
                now() + interval '1 hour', now() + interval '1 day'
         FROM accounts WHERE id=$3",
    )
    .bind(session_hash.as_slice())
    .bind(&csrf)
    .bind(account)
    .execute(&pool)
    .await?;
    let context = BrowserContext {
        account_id: Some(account),
        session_hash: Some(session_hash.to_vec()),
        csrf_token: csrf.clone(),
        ..BrowserContext::default()
    };
    let app: Router = configured_router(pool.clone(), |context: BrowserContext, _| async {
        Ok(context)
    });
    let app = app.layer(axum::Extension(context));
    let submission = oteryn_core::new_id();
    let post = || {
        Request::post("/en/account/characters/new")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("name=Aldric&world={world}&submission={submission}&_csrf={csrf}&sex=Male&vocation=Knight")))
    };
    let first = app.clone().oneshot(post()?).await?.status();
    let retry = app.oneshot(post()?).await?.status();
    let count = sqlx::query_scalar("SELECT count(*) FROM character_commands")
        .fetch_one(&pool)
        .await?;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    Ok(Some((first, retry, count)))
}

#[cfg(test)]
#[path = "game_routes_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "game_routes_store_tests.rs"]
mod store_tests;

impl Configuration {
    /// Profiles available to the staff browser routes.
    pub fn enforcement_profiles(
        &self,
    ) -> Result<enforcement::Profiles, Box<dyn std::error::Error>> {
        if self.enforcement_browser_available()
            && crate::internal_tls::Config::from_env()?.is_some()
        {
            Ok(enforcement::Settings::from_lookup(|key| self.values.get(key).cloned()).profiles)
        } else {
            Ok(enforcement::Profiles::default())
        }
    }

    pub fn enforcement_browser_available(&self) -> bool {
        let Ok(bindings) = &self.registry else {
            return false;
        };
        let settings = enforcement::Settings::from_lookup(|key| self.values.get(key).cloned());
        let restore_enabled = self
            .values
            .get("PORTAL_GAME_RESTORE_NOTICE_ENABLED")
            .map(String::as_str)
            == Some("true");
        enforcement_exchange_configured(settings, bindings)
            && (!restore_enabled
                || restore_notice_qualified(
                    &restore_settings(
                        &self.values,
                        true,
                        qualified_configured_environment(&self.values),
                    ),
                    bindings,
                ))
    }

    /// Expiry publishes through the database. The qualified exchange may run
    /// in a separate serve process that owns the internal TLS listener.
    pub fn enforcement_expiry_profiles(&self) -> enforcement::Profiles {
        let Ok(bindings) = &self.registry else {
            return enforcement::Profiles::default();
        };
        let get = |key: &str| self.values.get(key).cloned();
        let enforcement = enforcement::Settings::from_lookup(get);
        let restore_enabled = get("PORTAL_GAME_RESTORE_NOTICE_ENABLED").as_deref() == Some("true");
        let restore = restore_settings(
            &self.values,
            restore_enabled,
            qualified_configured_environment(&self.values),
        );
        let available = enforcement_exchange_configured(enforcement, bindings)
            && (!restore.enabled || restore_notice_qualified(&restore, bindings));
        if available {
            enforcement.profiles
        } else {
            enforcement::Profiles::default()
        }
    }
}
