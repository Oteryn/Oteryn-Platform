//! Production composition of the native game login path (plan §6, T17, T18,
//! T19, T34): OAuth access token -> ticket -> native admission, the client's
//! character list and the LCFA ingestion on the internal mTLS listener.
//!
//! Every account check goes through the sanctions guard, so a suspended,
//! closed or unknown account gets no ticket, no character list and no
//! admission. Each surface keeps its own default-off flag:
//! `PORTAL_GAME_TICKETS_ENABLED` (tickets and native characters),
//! `PORTAL_NATIVE_ADMISSIONS_ENABLED` (admission), `OTERYN_LCFA_ENABLED` (the
//! character projection) and `PORTAL_LCFA_INTERNAL_IDENTITY` (LCFA ingestion on
//! the internal listener).
//!
//! Admission grants (T19c) are issued only with
//! `PORTAL_NATIVE_ADMISSION_GRANTS_ENABLED=true` and `OTERYN_ENV` `testing` or
//! `preprod`; production never loads the signing key. The key
//! comes from the encrypted custody file `PORTAL_NATIVE_ADMISSION_KEY_CUSTODY_FILE`
//! wrapped by `PORTAL_NATIVE_ADMISSION_KEY_WRAPPING_KEY_FILE`, trusted in the
//! registry scope of `GAME_AUTH_NATIVE_EVIDENCE_FRESH_KEY_PURPOSE` with the
//! witness directory `GAME_AUTH_NATIVE_EVIDENCE_HIGH_WATER_DIRECTORY`; the TTL
//! is `PORTAL_NATIVE_ADMISSION_GRANT_TTL_SECONDS` (5..=30, default 20) and the
//! route is selected from the `GAME_AUTH_NATIVE_RUNTIME_STATUS_*` read model.
//!
//! Protocol 3 (contract §19) is a separate default-off switch,
//! `PORTAL_NATIVE_PROTOCOL3_ENABLED`, in the same environments. Recovery
//! handles additionally need `PORTAL_NATIVE_RECOVERY_ENABLED` and
//! `OTERYN_ENV=testing` (owner decision U21). The §19.4 `native-recoveries`
//! issuer then signs with its own §19.5 custody,
//! `PORTAL_NATIVE_RECOVERY_KEY_CUSTODY_FILE` wrapped by
//! `PORTAL_NATIVE_RECOVERY_KEY_WRAPPING_KEY_FILE`, trusted in the
//! `existing_actor_recovery` scope of `urn:oteryn:platform:game-recovery`.
use axum::{Router, routing::get};
use oteryn_characters::{lcfa, overview};
use oteryn_gameauth::{admission, devices::PlatformAuthority, keys::KeyError, oauth, tickets};
use oteryn_internal_api::guard::{Binding, Identity, IdentityMap};
use oteryn_support::sanctions::{AdmissionAccounts, Features, GuardedAdmission, GuardedTickets};
use sqlx::PgPool;
use std::{ffi::OsString, sync::Arc};

/// DNS SAN of the Game LCFA producer certificate on the internal listener.
pub const LCFA_IDENTITY: &str = "PORTAL_LCFA_INTERNAL_IDENTITY";

/// Enforcement is not optional on this path: game access always runs the
/// sanctions check; the surfaces themselves stay behind their own flags.
const FEATURES: Features = Features {
    sanctions: false,
    game_access: true,
};

/// The T16 OAuth verifier (native client allowlist, generations, consumption)
/// behind the suspension guard.
pub fn ticket_authority(config: oauth::Config) -> Arc<dyn tickets::OAuthAuthority> {
    Arc::new(GuardedTickets::new(
        PlatformAuthority {
            oauth: config,
            projection_authority: String::new(),
        },
        FEATURES,
    ))
}

/// Device ticket and character operations share the OAuth route's guard wrapper.
pub fn device_authority(
    config: oauth::Config,
    projection_authority: String,
) -> Arc<dyn oteryn_gameauth::devices::NativeAuthority> {
    Arc::new(GuardedDevices(GuardedTickets::new(
        PlatformAuthority {
            oauth: config,
            projection_authority,
        },
        FEATURES,
    )))
}

/// Keep enrollment behind the same account-locked sanctions decision as use.
/// The shared ticket wrapper already guards rotations; revocation remains
/// credential-based and does not depend on game access.
struct GuardedDevices(GuardedTickets<PlatformAuthority>);
impl oteryn_gameauth::devices::NativeAuthority for GuardedDevices {
    fn deployment_ready(&self) -> Result<(), oteryn_gameauth::devices::Failure> {
        self.0.deployment_ready()
    }
    fn enroll<'a>(
        &'a self,
        db: &'a mut sqlx::PgConnection,
        bearer: &'a str,
    ) -> oteryn_gameauth::devices::NativeFuture<'a, oteryn_gameauth::devices::Enrollment> {
        Box::pin(async move {
            let enrollment = self.0.enroll(db, bearer).await?;
            oteryn_support::sanctions::require_game_access(
                db,
                enrollment.authorization.account_id,
                FEATURES,
            )
            .await
            .map_err(|error| match error {
                oteryn_support::sanctions::Error::Denied
                | oteryn_support::sanctions::Error::InvalidInput => {
                    oteryn_gameauth::devices::Failure::Denied
                }
                _ => oteryn_gameauth::devices::Failure::Unavailable,
            })?;
            Ok(enrollment)
        })
    }
    fn verify<'a>(
        &'a self,
        db: &'a mut sqlx::PgConnection,
        auth: &'a oteryn_gameauth::devices::Authorization,
    ) -> oteryn_gameauth::devices::NativeFuture<'a, ()> {
        self.0.verify(db, auth)
    }
    fn use_native<'a>(
        &'a self,
        db: &'a mut sqlx::PgConnection,
        auth: &'a oteryn_gameauth::devices::Authorization,
        family: uuid::Uuid,
        purpose: oteryn_gameauth::devices::Purpose,
    ) -> oteryn_gameauth::devices::NativeFuture<'a, oteryn_gameauth::devices::NativeResult> {
        self.0.use_native(db, auth, family, purpose)
    }
}

/// Ticket redemption, the character check and grant issuance behind the
/// suspension guard. Without a live LCFA source the issuer answers
/// `NATIVE_LOGIN_ROUTE_UNAVAILABLE`; without permitted issuance and a signer,
/// `NATIVE_LOGIN_UNAVAILABLE`.
pub fn admission_authority(
    projection: &lcfa::Settings,
    issuance: admission::Issuance,
) -> GuardedAdmission<admission::NativeTickets> {
    GuardedAdmission::new(
        admission::NativeTickets {
            projection_authority: if projection.enabled {
                projection.source_authority.clone()
            } else {
                String::new()
            },
            issuance,
        },
        FEATURES,
    )
}

/// Fresh custody secret-file failures refuse startup. Other signer failures
/// leave the corresponding issuer unavailable.
fn startup_signer(
    result: Result<Option<Arc<dyn admission::GrantSigner>>, KeyError>,
    purpose: &str,
    required_file: bool,
) -> Result<Option<Arc<dyn admission::GrantSigner>>, KeyError> {
    match result {
        Err(error @ KeyError::SecretFile(..)) if required_file => Err(error),
        Err(error) => {
            tracing::warn!(%error, %purpose, "native grant signer unavailable");
            Ok(None)
        }
        Ok(signer) => Ok(signer),
    }
}

pub fn issuance(
    pool: PgPool,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<admission::Issuance, KeyError> {
    let mut issuance = admission::Issuance::configured(&lookup);
    issuance.signer = startup_signer(
        admission::configured_signer(pool, &issuance, lookup),
        "admission",
        true,
    )?;
    Ok(issuance)
}

/// The protocol 3 policy over the issuance's runtime read model (§19.1).
pub fn protocol3(
    issuance: &admission::Issuance,
    lookup: impl Fn(&str) -> Option<String>,
) -> Option<admission::Protocol3> {
    admission::Protocol3::configured(lookup, issuance.runtime.clone())
}

/// The §19.4 recovery issuer, composed only while protocol 3 recovery handles
/// are on (testing only, U21) and issuance is permitted. Recovery uses its own
/// signing custody and keeps the existing unavailable state for signer state errors.
pub fn recovery_issuer(
    pool: PgPool,
    issuance: &admission::Issuance,
    protocol3: Option<&admission::Protocol3>,
    projection: &lcfa::Settings,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<admission::RecoveryIssuer>, KeyError> {
    if !matches!(
        protocol3.map(|settings| settings.handles),
        Some(admission::Handles::On { .. })
    ) {
        return Ok(None);
    }
    let Ok(clock_uncertainty_seconds) = admission::clock_uncertainty(&lookup) else {
        return Ok(None);
    };
    let signer = startup_signer(
        admission::configured_recovery_signer(pool, issuance, lookup),
        "recovery",
        false,
    )?;
    Ok(Some(admission::RecoveryIssuer {
        signer,
        projection_authority: if projection.enabled {
            projection.source_authority.clone()
        } else {
            String::new()
        },
        ttl_seconds: issuance.ttl_seconds,
        clock_uncertainty_seconds,
    }))
}

pub fn admission_accounts() -> AdmissionAccounts {
    AdmissionAccounts(FEATURES)
}

/// `POST /api/v1/game-auth/tickets` and `GET /api/v1/game-auth/native-characters`.
pub fn player_router(pool: PgPool) -> Router {
    oteryn_player_api::configured_router(
        pool.clone(),
        ticket_authority(oauth::Config::from_env()),
        Arc::new(overview::Accounts(pool)),
    )
}

/// Loopback `native-admissions` listener for the login gateway.
pub async fn start_admission_listener(
    pool: PgPool,
    stop: crate::drain::Stop,
) -> Result<Option<tokio::task::JoinHandle<std::io::Result<()>>>, Box<dyn std::error::Error>> {
    start_admission_listener_with(
        pool,
        overview::configured_projection(),
        |key| std::env::var_os(key),
        crate::drain::stopped(stop),
    )
    .await
}

/// Zero for an unreadable value: the issuer refuses every request with it.
fn admission_requests_per_minute(value: Option<String>) -> u32 {
    value.map_or(
        admission::AdmissionConfig::DEFAULT_REQUESTS_PER_MINUTE,
        |v| v.parse().unwrap_or(0),
    )
}

pub(crate) fn admission_settings(
    pool: &PgPool,
    projection: &lcfa::Settings,
    lookup: impl Fn(&str) -> Option<OsString>,
) -> Result<(admission::Issuance, admission::AdmissionConfig), Box<dyn std::error::Error>> {
    let text = |key: &str| lookup(key).and_then(|value| value.into_string().ok());
    let enabled = text("PORTAL_NATIVE_ADMISSIONS_ENABLED").as_deref() == Some("true");
    Ok(if enabled {
        let issuance = issuance(pool.clone(), text)?;
        let protocol3 = protocol3(&issuance, text);
        let recovery = recovery_issuer(
            pool.clone(),
            &issuance,
            protocol3.as_ref(),
            projection,
            text,
        )?;
        let config = admission::AdmissionConfig {
            enabled,
            tokens: admission::ServiceTokens::configured(&lookup)?,
            requests_per_minute: admission_requests_per_minute(text(
                "PORTAL_NATIVE_ADMISSION_REQUESTS_PER_MINUTE",
            )),
            signer: issuance.signer.clone(),
            protocol3,
            recovery,
        };
        (issuance, config)
    } else {
        (
            admission::Issuance::default(),
            admission::AdmissionConfig::default(),
        )
    })
}

async fn start_admission_listener_with(
    pool: PgPool,
    projection: lcfa::Settings,
    lookup: impl Fn(&str) -> Option<OsString>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<Option<tokio::task::JoinHandle<std::io::Result<()>>>, Box<dyn std::error::Error>> {
    let text = |key: &str| lookup(key).and_then(|value| value.into_string().ok());
    let (issuance, config) = admission_settings(&pool, &projection, &lookup)?;
    let enabled = config.enabled;
    let readiness = admission::authenticated_release(
        crate::readiness::issuer_routes(pool.clone(), &issuance, &projection, &config),
        config.tokens.clone(),
    );
    let app = admission::router(
        pool,
        config,
        Arc::new(admission_accounts()),
        Arc::new(admission_authority(&projection, issuance)),
    )
    .merge(readiness)
    .route("/health", get(|| async { "ok" }));
    #[cfg(test)]
    crate::record_route_registrations("admission", &app)?;
    let address =
        text("PORTAL_NATIVE_ADMISSION_BIND").unwrap_or_else(|| "127.0.0.1:8091".to_owned());
    let start = async {
        let address: std::net::SocketAddr = address.parse()?;
        if !address.ip().is_loopback() {
            return Err("native admission listener requires loopback private ingress".into());
        }
        let listener = tokio::net::TcpListener::bind(address).await?;
        Ok::<_, Box<dyn std::error::Error>>(tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await
        }))
    };
    match start.await {
        Ok(listener) => Ok(Some(listener)),
        // Keep private liveness and refusals where the disabled listener can bind.
        Err(error) if !enabled => {
            tracing::warn!(%error, "disabled admission listener unavailable");
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// LCFA snapshot and watermark ingestion for the internal mTLS listener, keyed
/// to its own certificate identity; `None` when the identity is not set.
pub fn lcfa_router(
    pool: PgPool,
    identity: Option<String>,
    settings: lcfa::Settings,
) -> Result<Option<Router>, Box<dyn std::error::Error>> {
    let Some(identity) = identity.filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    let identities = IdentityMap::new(vec![Binding {
        identity: Identity::san(&identity).map_err(|_| format!("invalid {LCFA_IDENTITY}"))?,
        group: "native-account-characters".into(),
    }])
    .map_err(|_| format!("invalid {LCFA_IDENTITY}"))?;
    let projection =
        lcfa::Projection::new(pool.clone(), settings, Arc::new(overview::Accounts(pool)));
    Ok(Some(oteryn_web::internal_character_router(
        projection,
        Arc::new(identities),
    )))
}

#[cfg(test)]
#[path = "game_login_tests.rs"]
mod tests;
