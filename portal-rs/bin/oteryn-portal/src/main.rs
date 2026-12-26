//! Oteryn portal binary with server roles and one-off operator commands.

use std::{
    collections::HashMap,
    ffi::OsString,
    fs::{self, File},
    io::{self, Read},
    path::Path,
    process::ExitCode,
};

use oteryn_content::pages::{LegalEdition, legal, publish_legal_edition};
use oteryn_core::Config;
use oteryn_identity::export;
use oteryn_web::AppState;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Serve,
    Migrate,
    InstallLegalPages,
    PublishLegalEdition,
    CheckSignupLegal,
    CheckSignupLegalUpgrade,
    Worker,
}

fn parse_role(arg: Option<&str>) -> Option<Role> {
    match arg {
        Some("serve") | None => Some(Role::Serve),
        Some("migrate") => Some(Role::Migrate),
        Some("install-legal-pages") => Some(Role::InstallLegalPages),
        Some("publish-legal-edition") => Some(Role::PublishLegalEdition),
        Some("check-signup-legal") => Some(Role::CheckSignupLegal),
        Some("check-signup-legal-upgrade") => Some(Role::CheckSignupLegalUpgrade),
        Some("worker") => Some(Role::Worker),
        Some(_) => None,
    }
}

fn image_build_revision(revision: Option<&str>) -> Option<&str> {
    revision.filter(|sha| {
        sha.len() == 40
            && sha
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

#[test]
fn image_build_revision_requires_full_lowercase_sha() {
    let sha = "0123456789abcdef0123456789abcdef01234567";
    assert_eq!(image_build_revision(Some(sha)), Some(sha));
    for invalid in [None, Some(&sha[..39]), Some(""), Some(&"G".repeat(40))] {
        assert_eq!(image_build_revision(invalid), None);
    }
    assert_eq!(image_build_revision(Some(&sha.to_uppercase())), None);
}

#[cfg(test)]
#[test]
fn legal_install_requires_an_explicit_disposable_profile() {
    for profile in [None, Some("production"), Some("preprod"), Some("unknown")] {
        assert!(!legal::permits_install(profile));
    }
    for profile in ["local", "testing"] {
        assert!(legal::permits_install(Some(profile)));
    }
}

const REQUIRED_STATIC_ASSETS: &[&str] = &[
    "css/tokens.css",
    "css/components.css",
    "css/home.css",
    "thais/shell.css",
    "thais/interior.css",
    "thais/home.css",
    "account/game-login.js",
    "atlas/viewer.js",
    "js/admin-downloads.js",
    "js/journal-reminders.js",
    "passkeys.js",
    "thais/home.js",
];

fn static_directory() -> String {
    std::env::var("OTERYN_STATIC_DIR").unwrap_or_else(|_| "static".to_owned())
}

fn check_image(directory: &Path) -> ExitCode {
    if !directory.is_dir() {
        return ExitCode::FAILURE;
    }

    // Qualify browser assets even when features using them are disabled.
    for asset in REQUIRED_STATIC_ASSETS {
        let path = directory.join(asset);
        let result = fs::metadata(&path).and_then(|metadata| {
            if !metadata.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expected a regular file",
                ));
            }
            fs::read(&path).map(|_| ())
        });
        if let Err(error) = result {
            eprintln!("image check failed: {}: {error}", path.display());
            return ExitCode::FAILURE;
        }
    }

    println!(
        "oteryn-portal {}: serve worker migrate gateway",
        env!("CARGO_PKG_VERSION")
    );
    ExitCode::SUCCESS
}

#[tokio::main]
async fn main() -> ExitCode {
    let arg = std::env::args().nth(1);
    if arg.as_deref() == Some("build-revision") {
        return match image_build_revision(option_env!("OTERYN_BUILD_COMMIT")) {
            Some(sha) => {
                println!("{sha}");
                ExitCode::SUCCESS
            }
            None => {
                eprintln!("No valid build revision was compiled into this portal.");
                ExitCode::FAILURE
            }
        };
    }
    if arg.as_deref() == Some("check-config") {
        return check_config::command(&std::env::args_os().skip(2).collect::<Vec<_>>());
    }
    if arg.as_deref() == Some("check-readiness") {
        let args: Vec<_> = std::env::args().skip(2).collect();
        return match readiness::command(&args).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("readiness failed: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if arg.as_deref() == Some("check-image") {
        return check_image(Path::new(&static_directory()));
    }
    // Seed commands print one JSON object on stdout, so they run before logging starts.
    if std::env::args().nth(1).as_deref() == Some("seed") {
        return seed::main().await;
    }
    // Operator issuance prints only the intent on stdout, so it also runs before logging.
    if std::env::args().nth(1).as_deref() == Some("bootstrap-intent") {
        return bootstrap_intent::main().await;
    }
    // Operator route publication prints one JSON object, so it also runs before logging.
    if std::env::args().nth(1).as_deref() == Some("game-route") {
        return game_route_cli::main().await;
    }
    if arg.as_deref() == Some("first-admin") {
        return first_admin_cli::main().await;
    }
    if arg.as_deref() == Some("admin-cli") {
        return admin_cli::main().await;
    }
    if std::env::args().nth(1).as_deref() == Some("catalog") {
        return catalog_cli::main().await;
    }
    if arg.as_deref() == Some("closure-reconcile") {
        return closure_reconcile_cli::main().await;
    }
    if arg.as_deref() == Some("retention-archive") {
        return retention_archive_cli::main().await;
    }
    if std::env::args().nth(1).as_deref() == Some("commerce-refunds-reconcile") {
        return refund_reconcile_cli::main().await;
    }
    if std::env::args().nth(1).as_deref() == Some("migrate") && std::env::args_os().nth(2).is_some()
    {
        if std::env::args_os().nth(2).as_deref() == Some(std::ffi::OsStr::new("status"))
            && std::env::args_os().nth(3).is_none()
        {
            return readiness::migration_status().await;
        }
        eprintln!("usage: oteryn-portal migrate [status]");
        return ExitCode::from(2);
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .json()
        .init();

    if arg.as_deref() == Some("downloads-publish") {
        return oteryn_downloads::command::run().await;
    }
    if arg.as_deref() == Some("gateway") {
        return match gateway::run().await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                tracing::error!(%error, "gateway stopped");
                ExitCode::FAILURE
            }
        };
    }
    let Some(role) = parse_role(arg.as_deref()) else {
        tracing::error!(role = ?arg, "unknown role; expected serve, migrate, install-legal-pages, publish-legal-edition, check-signup-legal, check-signup-legal-upgrade or worker");
        return ExitCode::from(2);
    };
    match run(role).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, ?role, "portal stopped");
            ExitCode::FAILURE
        }
    }
}

const PUBLISH_LEGAL_USAGE: &str = "usage: oteryn-portal publish-legal-edition --actor <account uuid> --slug <terms-of-service|privacy-policy|cookie-policy> --locale <en|pl> --title <text> --body-file <path> --version <v> --effective <YYYY-MM-DD> --reason <text> --final-approved";

fn parse_legal_edition_args(
    mut args: impl Iterator<Item = OsString>,
) -> Result<(uuid::Uuid, LegalEdition), Box<dyn std::error::Error>> {
    let mut values = HashMap::new();
    let mut final_approved = false;
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--final-approved") if !final_approved => final_approved = true,
            Some(
                "--actor" | "--slug" | "--locale" | "--title" | "--body-file" | "--version"
                | "--effective" | "--reason",
            ) => {
                let value = args.next().ok_or(PUBLISH_LEGAL_USAGE)?;
                if values.insert(flag, value).is_some() {
                    return Err(PUBLISH_LEGAL_USAGE.into());
                }
            }
            _ => return Err(PUBLISH_LEGAL_USAGE.into()),
        }
    }
    if !final_approved {
        return Err(PUBLISH_LEGAL_USAGE.into());
    }
    let body_file = values
        .remove(std::ffi::OsStr::new("--body-file"))
        .ok_or(PUBLISH_LEGAL_USAGE)?;
    let mut value = |key: &str| {
        values
            .remove(std::ffi::OsStr::new(key))
            .and_then(|value| value.into_string().ok())
            .ok_or(PUBLISH_LEGAL_USAGE)
    };
    let actor = uuid::Uuid::parse_str(&value("--actor")?)?;
    let mut edition = LegalEdition {
        reason: value("--reason")?,
        slug: value("--slug")?,
        locale: value("--locale")?,
        title: value("--title")?,
        body: String::new(),
        version: value("--version")?,
        effective: value("--effective")?,
    };
    // 100,000 Unicode scalar values can occupy at most 400,000 UTF-8 bytes.
    File::open(body_file)?
        .take(400_001)
        .read_to_string(&mut edition.body)?;
    if edition.body.len() > 400_000 {
        return Err("--body-file exceeds the CMS body limit".into());
    }
    Ok((actor, edition))
}

async fn run(role: Role) -> Result<(), Box<dyn std::error::Error>> {
    run_configured(
        role,
        #[cfg(test)]
        None,
    )
    .await
}

async fn run_configured(
    role: Role,
    #[cfg(test)] test_listener: Option<(tokio::net::TcpListener, std::net::SocketAddr)>,
) -> Result<(), Box<dyn std::error::Error>> {
    let legal_profile = std::env::var("OTERYN_ENV").ok();
    if role == Role::InstallLegalPages && !legal::permits_install(legal_profile.as_deref()) {
        return Err(
            "install-legal-pages requires explicit OTERYN_ENV=local or OTERYN_ENV=testing".into(),
        );
    }
    let config = Config::from_env()?;
    let db = oteryn_web::session::configured_pool_sized(
        config.database_url(),
        config
            .database_max_connections
            .unwrap_or(oteryn_db::DEFAULT_MAX_CONNECTIONS),
    )?;
    if matches!(role, Role::Worker) {
        return worker::run(db).await;
    }
    match role {
        Role::Migrate => {
            // An installed predecessor helper can still call the same migrate command.
            if std::env::var_os("OTERYN_ORACLE_DEPLOY_IMAGE").is_some() {
                oracle_migrations::run(&db, true).await?;
            } else {
                oteryn_db::migrate(&db).await?;
            }
            tracing::info!("migrations applied");
        }
        Role::InstallLegalPages => {
            let installed = legal::install(&db, legal_profile.as_deref()).await?;
            tracing::info!(installed, "default legal document pairs installed");
        }
        Role::PublishLegalEdition => {
            let (actor, edition) = parse_legal_edition_args(std::env::args_os().skip(2))?;
            publish_legal_edition(&db, actor, edition).await?;
            tracing::info!(%actor, "legal edition published");
        }
        Role::CheckSignupLegal => {
            oracle_migrations::check_signup_legal(&db).await?;
        }
        Role::CheckSignupLegalUpgrade => {
            oracle_migrations::run(&db, false).await?;
        }
        Role::Worker => {
            tracing::info!("worker started");
            tokio::signal::ctrl_c().await?;
        }
        Role::Serve => {
            use oteryn_identity::abuse::turnstile::Verifier;
            let password_hash_limit = oteryn_identity::password::configure()?;
            tracing::info!(password_hash_limit, "password hashing bounded");
            #[cfg(not(test))]
            let turnstile = Verifier::from_env()?;
            #[cfg(test)]
            let turnstile = match &test_listener {
                Some((_, verify_address)) => Verifier::from_lookup(|name| {
                    if name == "OTERYN_TURNSTILE_VERIFY_URL" {
                        Some(format!("http://{verify_address}/siteverify"))
                    } else {
                        std::env::var(name).ok()
                    }
                })?,
                None => Verifier::from_env()?,
            };
            let proxies = oteryn_web::ratelimit::TrustedProxies::configured()?;
            let internal_configuration = game_routes::Configuration::from_env()?;
            if internal_configuration.refuses_catalog_push() {
                return Err("the world catalogue push is on and an internal identity setting is invalid or reuses an identity".into());
            }
            let lcfa_settings = oteryn_characters::overview::configured_projection();
            let lcfa_eligible = lcfa_settings.available();
            let lcfa = game_login::lcfa_router(
                db.clone(),
                std::env::var(game_login::LCFA_IDENTITY).ok(),
                lcfa_settings,
            )?;
            let enforcement_profiles = if lcfa_eligible && lcfa.is_some() {
                internal_configuration.enforcement_profiles()?
            } else {
                oteryn_support::sanctions::enforcement::Profiles::default()
            };
            let character_enforcement_available = enforcement_profiles
                .enabled(oteryn_support::sanctions::enforcement::Profile::Mute)
                || enforcement_profiles
                    .enabled(oteryn_support::sanctions::enforcement::Profile::Jail);
            let internal_tls_config = internal_tls::Config::from_env()?;
            let catalog_db = db.clone();
            let catalog_ready = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let refresh_ready = catalog_ready.clone();
            tokio::spawn(async move {
                match oteryn_world::catalog::refresh_in_background(catalog_db, refresh_ready).await
                {
                    Ok(Ok(Some(snapshot))) => {
                        tracing::info!(%snapshot, "native catalog refresh verified")
                    }
                    Ok(Ok(None)) => {}
                    _ => tracing::warn!(
                        "native catalog refresh refused; configured public source unavailable"
                    ),
                }
            });
            let bazaar = oteryn_bazaar::game::runtime::Runtime::configured(db.clone()).await?;
            let closure = account_closure::configured(db.clone())?;
            let game_ingress = game_ingress::GameIngress::configured(
                db.clone(),
                account_closure::private_ingress(db.clone(), &closure, config.environment)?,
                bazaar.as_ref(),
            )?;
            let (stop, receiver) = tokio::sync::watch::channel(());
            let admission_listener =
                game_login::start_admission_listener(db.clone(), receiver.clone()).await?;
            let static_dir = static_directory();
            let app = oteryn_web::router_with_portal_entry_points(
                AppState { db: db.clone() },
                &static_dir,
            );
            let app = oteryn_community::home::feed(db.clone()).layer(app);
            let app = app.merge(oteryn_community::ingest::configured_router(db.clone()));
            let app = app.merge(oteryn_web::favicon::router());
            let app = app.merge(oteryn_community::deaths::configured_router(db.clone()));
            let app = app.merge(oteryn_community::guilds::configured_router(db.clone()));
            let app = app.merge(oteryn_community::houses::configured_router(db.clone()));
            let app = app.merge(oteryn_community::directory_status(db.clone())?);
            // G-4 skills (public) and owner-only character pages; ingest is internal only.
            let app = app.merge(oteryn_community::families::configured_router(db.clone()));
            let app = app.merge(oteryn_community::v2_watermark::configured_router(
                db.clone(),
            ));
            let app = app.merge(world_status::configured_router(db.clone())?);
            let app = app.merge(oteryn_community::online::configured_router(db.clone()));
            let app = app
                .merge(oteryn_community::referrals::campaign::web::configured_router(db.clone())?);
            let app = app.merge(oteryn_downloads::router_with_channel_policy(
                db.clone(),
                oteryn_downloads::FeatureFlags {
                    downloads: std::env::var("OTERYN_DOWNLOADS_ENABLED")
                        .is_ok_and(|value| value == "true"),
                },
                oteryn_web::ratelimit::finish_routes,
            ));
            let app = featured_achievements::mount(app, db.clone());
            let app = app.merge(oteryn_community::rankings::configured_router(db.clone()));
            let app = app.merge(oteryn_wiki::calculators::configured_router(db.clone()));
            let app = app.merge(oteryn_community::party::configured_router(db.clone())?);
            let origin = std::env::var("OTERYN_PUBLIC_ORIGIN")
                .unwrap_or_else(|_| "http://localhost:3000".to_owned());
            let production = std::env::var("OTERYN_ENV").is_ok_and(|value| value == "production");
            // A public container of a split deployment (panel off) mounts no
            // staff-only router, starts none of their tasks and needs none of
            // their settings.
            let staff_panel = oteryn_admin::web::PanelConfig::configured()?.admin_panel;
            match std::env::var("OTERYN_CHARACTER_NAMELOCK_RENAME_ENABLED").as_deref() {
                Ok("false") | Err(std::env::VarError::NotPresent) => {}
                Ok("true") if staff_panel && lcfa_eligible && lcfa.is_some()
                    && oteryn_identity::navigation::sudo_enabled()
                    && oteryn_identity::navigation::overview_enabled()
                    && internal_configuration.namelock_ready()
                    && oteryn_admin::control_http::namelock_ready()? => {}
                _ => return Err("invalid namelock flag or missing character services and signed staff control prerequisites".into()),
            }
            let (app, analytics_wire) = if staff_panel {
                let (analytics, analytics_wire) =
                    oteryn_admin::analytics::configured_routers(db.clone())?;
                let app = app
                    .merge(oteryn_admin::console::configured_router(db.clone())?)
                    .merge(analytics)
                    .merge(oteryn_admin::control_http::configured_router(db.clone())?)
                    .merge(oteryn_admin::host_lifecycle::configured_router(db.clone())?)
                    .merge(oteryn_admin::ip_bans::configured_router(db.clone())?)
                    .merge(oteryn_admin::name_locks::configured_router(db.clone())?)
                    .merge(oteryn_admin::operations::configured_router(db.clone())?)
                    .merge(oteryn_admin::console::access::configured_router(
                        db.clone(),
                    )?);
                (app, analytics_wire)
            } else {
                for ignored in [
                    "OTERYN_ADMIN_ANALYTICS_INGEST",
                    "PORTAL_ADMIN_CONTROL_ENABLED",
                ] {
                    if std::env::var(ignored).as_deref() == Ok("true") {
                        tracing::warn!(setting = ignored, "ignored without OTERYN_ADMIN_PANEL");
                    }
                }
                // The Game analytics wire keeps its documented disabled answer.
                (app, oteryn_admin::analytics::disabled_router(db.clone())?)
            };
            let staff_confirmation = credentials_http::staff_confirmation_routes(db.clone());
            let app = if staff_confirmation.has_routes() {
                app.merge(oteryn_admin::web::configured_guard(
                    staff_confirmation,
                    db.clone(),
                    oteryn_admin::rbac::Permission::GrantRoles,
                )?)
            } else {
                app
            };
            let app = app.merge(credentials_http::configured_sanction_routes(db.clone())?);
            let app = app.merge(oteryn_admin::staff_invites::router(
                db.clone(),
                registration_delivery::staff_invite_key(&db),
            )?);
            let app = app.merge(oteryn_admin::status::configured_router(db.clone())?);
            let app = app.merge(oteryn_downloads::admin::configured_router(db.clone())?);
            let app = if character_enforcement_available {
                let enforcement = oteryn_support::sanctions::enforcement::configured_browser(
                    db.clone(),
                    enforcement_profiles,
                )?;
                if enforcement.has_routes() {
                    app.merge(enforcement).layer(axum::Extension(
                        oteryn_admin::console::enforcement::BrowserEnabled,
                    ))
                } else {
                    app
                }
            } else {
                app
            };
            let (admin, pass) = admin_and_pass_routes(db.clone())?;
            let app = app.merge(admin);
            let app = app.merge(oteryn_store::web_orders::mount(db.clone()));
            let app = app.merge(oteryn_store::web_entitlements::mount(db.clone()));
            let (checkout, checkout_availability) = coin_purchases::configured_router(db.clone());
            let app = app.merge(checkout);
            let wiki_entities =
                oteryn_wiki::entities::EntityState::configured(db.clone(), catalog_ready.clone());
            let wiki_entities_enabled = wiki_entities.enabled();
            let wiki_links: std::sync::Arc<dyn oteryn_atlas::web::WikiLinks> =
                std::sync::Arc::new(wiki_entities.clone());
            let app = app.merge(
                oteryn_atlas::web::configured_router(db.clone())
                    .layer(axum::Extension(wiki_links.clone()))
                    .layer(axum::Extension(oteryn_atlas::web::WikiEntityLinks(
                        wiki_entities_enabled,
                    ))),
            );
            let app = app.merge(login_http::configured_router(db.clone()));
            let app = app.merge(oteryn_content::pages::configured_router(db.clone())?);
            let app = app.merge(oteryn_content::events::web::configured_router(db.clone())?);
            let app = app.merge(oteryn_wiki::web::configured_router(db.clone())?);
            let world_admin = oteryn_world::admin::configured_router(db.clone())?;
            let world_admin = match oteryn_atlas::web::configured_publication_check() {
                Some(check) => world_admin.layer(axum::Extension(check)),
                None => world_admin,
            };
            let app = app.merge(world_admin);
            let app = app.merge(oteryn_content::news::configured_router(db.clone())?);
            let app = app.merge(oteryn_content::announcements::configured_router(
                db.clone(),
            )?);
            let app = app.merge(oteryn_stats::character::http::configured_router(db.clone()));
            let app = app.merge(oteryn_stats::watch::http::configured_router(db.clone()));
            let app = app.merge(oteryn_stats::rankings::configured_router(db.clone()));
            let app = app.merge(oteryn_stats::world::http::configured_router(db.clone()));
            let app = app.merge(oteryn_stats::guilds::http::configured_router(db.clone()));
            let app = app.merge(oteryn_content::media::configured_router(db.clone())?);
            let app = app.merge(game_login::player_router(db.clone()));
            let app = app.layer(axum::Extension(game_login::device_authority(
                oteryn_gameauth::oauth::Config::from_env(),
                std::env::var("OTERYN_NATIVE_DEVICE_PROJECTION_AUTHORITY").unwrap_or_default(),
            )));
            let app = app.merge(oteryn_support::reports::configured_router(db.clone()));
            let app = app.merge(oteryn_support::appeals::router(db.clone(), &origin));
            let app = app.merge(oteryn_admin::players::http::configured_router(
                db.clone(),
                internal_tls_config.is_some(),
            )?);
            let wizard_pool = db.clone();
            let wizard = oteryn_identity::security_wizard::configured(wizard_pool.clone())
                .layer(axum::middleware::from_fn(
                    |mut request: axum::extract::Request, next: axum::middleware::Next| async move {
                        if let Some(session) = request
                            .extensions()
                            .get::<oteryn_web::session::BrowserSession>()
                            && let Some(id) = session.account_id().await
                        {
                            request
                                .extensions_mut()
                                .insert(oteryn_identity::security_wizard::Viewer(id));
                        }
                        next.run(request).await
                    },
                ))
                .layer(axum::middleware::from_fn_with_state(
                    oteryn_web::session::SessionLayer::new(wizard_pool),
                    oteryn_web::session::middleware,
                ));
            let app = app.merge(wizard);
            let app = app.merge(oteryn_hirelings::web::configured_router(db.clone()));
            let app = app.merge(match &bazaar {
                Some(runtime) => runtime.browser_router(),
                None => oteryn_bazaar::characters::http::configured_router(),
            });
            let app = app.merge(oteryn_bazaar::history::router(db.clone(), &origin));
            let reset = reset_http::configured_router(db.clone());
            let password_recovery = reset.has_routes();
            let app = app.merge(reset);
            let app = app.merge(passkeys_http::configured_router(db.clone())?);
            let wiki_sitemap = wiki_entities.clone();
            let app = oteryn_wiki::entities::mount(app, wiki_entities);
            let app = oteryn_web::redirects::with_wiki_entity_aliases(app);
            let app = app.merge(oteryn_support::tickets::configured_router(db.clone())?);
            let (credentials, password_confirmation) = credentials_http::configured_router(
                db.clone(),
                closure.terminations.accepts_requests()
                    && oteryn_identity::navigation::game_closure_enabled(),
            );
            let app = app.merge(credentials);
            let export = account_export_router(
                db.clone(),
                export::ExportConfig::configured(),
                password_confirmation,
            );
            let export_enabled = export.has_routes();
            let app = app.merge(export);
            let app = app.merge(profile_http::configured_router(db.clone()));
            let app = app.merge(oteryn_content::today::router_with_status(
                db.clone(),
                |pool| async move { oteryn_community::worlds::home_status(&pool).await },
            ));
            let app = app.layer(axum::middleware::from_fn_with_state(
                db.clone(),
                oteryn_content::announcements::banner,
            ));
            let email_change = email_change_http::configured_router(db.clone());
            let email_change_enabled = email_change.has_routes();
            let app = app.merge(email_change);
            let internal_listener_configured = internal_tls_config.is_some();
            let app = app.merge(oteryn_admin::commerce::configured_router(
                db.clone(),
                internal_configuration
                    .staff_store_settings(config.environment, internal_listener_configured),
            )?);
            let app = app.merge(oteryn_admin::entitlements::configured_router(db.clone())?);
            let app = app.merge(oteryn_admin::commerce::panels::configured(db.clone())?);
            let app = app.merge(oteryn_admin::controls::http::configured_router(db.clone())?);
            let app = sessions_http::configured(app, db.clone());
            let app = app.merge(privacy_web::configured_router(db.clone()));
            let app = app.merge(account_lifecycle_http::configured_router(
                db.clone(),
                closure.terminations.clone(),
            )?);
            let app = app.merge(account_lifecycle_http::configured_operator_router(
                db.clone(),
            )?);
            let store_settings = internal_configuration
                .browser_store_settings(config.environment, internal_listener_configured);
            let app = app.merge(shop_web::router(db.clone(), store_settings));
            let account_oauth = oteryn_gameauth::oauth::Config::from_env();
            use oteryn_admin::web::{AccountReadStatus, ReadAvailability};
            let configured = account_oauth.has_registered_client();
            // The deployed dashboard uses default flags and the Unavailable adapter.
            // The private feed has no wallet registration in this deployment.
            let dashboard = oteryn_playerdata::dashboard::Flags::default();
            let account_reads = AccountReadStatus {
                configured,
                journal: ReadAvailability::from_source(dashboard.dashboard, false),
                coins: ReadAvailability::from_source(false, configured),
            };
            let app = app
                .merge(oteryn_player_api::account_feed::configured_router(
                    db.clone(),
                    account_oauth,
                ))
                .merge(oteryn_playerdata::dashboard::configured_router(db.clone()))
                .layer(axum::Extension(account_reads));
            let staff_game_enforcement =
                internal_configuration.staff_enforcement_enabled(config.environment);
            let internal_routing_accepted = internal_configuration.identities_valid();
            let game_routes =
                game_routes::build(db.clone(), config.environment, internal_configuration).await;
            let profiles = if staff_game_enforcement
                && internal_listener_configured
                && game_routes.enforcement_exchange_available
            {
                enforcement_profiles
            } else {
                Default::default()
            };
            let app = app.merge(support_routes(db.clone(), &origin, profiles)?);
            let app = app.merge(
                oteryn_atlas::spawns::configured_router(db.clone(), wiki_entities_enabled)
                    .layer(axum::Extension(wiki_links.clone())),
            );
            let app = app.layer(axum::middleware::from_fn(
                oteryn_atlas::spawns::viewer_policy,
            ));
            let app = app.merge(oteryn_minigames::puzzles::configured_router(db.clone()));
            let app = if bazaar.is_none() {
                app.merge(oteryn_bazaar::items::web::configured_router())
            } else {
                app
            };
            let app = app
                .merge(oteryn_playerdata::hunts::web::configured_router(db.clone()))
                .merge(oteryn_admin::web::configured_guard(
                    oteryn_playerdata::hunts::web::status_router(),
                    db.clone(),
                    oteryn_admin::rbac::Permission::Access,
                )?);
            let app = app.merge(oteryn_playerdata::items::configured_router(db.clone()));
            let push = if bazaar.is_some() {
                oteryn_playerdata::reminders::push::WebPushTransport::configured()?
            } else {
                None
            };
            let app = app.merge(oteryn_playerdata::reminders::push::router(
                db.clone(),
                push.as_ref(),
            ));
            let app = app.merge(oteryn_playerdata::progress::web::router(db.clone()));
            let app = owner_surfaces::mount(app, db.clone());
            let route_report = (config.environment == oteryn_core::Environment::Testing)
                .then(|| std::env::var_os("PORTAL_E2E_ROUTE_REPORT"))
                .flatten();
            let mut fallback_routes = route_report.as_ref().map(|_| String::new());
            let app = mfa_http::configured(app, db.clone(), fallback_routes.as_mut())
                .await?
                .layer(axum::Extension(login_http::RecoveryLinks {
                    password: password_recovery,
                    email: email_change_enabled,
                    ..Default::default()
                }))
                .layer(axum::Extension(checkout_availability));
            let app = app.merge(search_routes::configured(
                db.clone(),
                wiki_entities_enabled,
                catalog_ready.clone(),
            ));
            let app = app.merge(oteryn_bazaar::moderation::web::configured_router(
                db.clone(),
                bazaar.clone(),
            ));
            let app = app.merge(oteryn_admin::bazaar::configured_router(
                db.clone(),
                bazaar.as_ref(),
            )?);
            let app = app.merge(oteryn_bazaar::activity::configured_router(db.clone()));
            let app = app.merge(oteryn_playerdata::places::configured_router(
                db.clone(),
                oteryn_atlas::web::configured_viewer_mounted(),
            ));
            let app = app.merge(oteryn_playerdata::reports::http::configured_router(
                db.clone(),
            ));
            let app = app.merge(oteryn_wiki::places::configured_with_catalog(db.clone()));
            let app = app.merge(pass);
            let app = app.merge(oteryn_minigames::league::web::configured_router(db.clone()));
            let app = app.merge(oteryn_minigames::collection_pvp::http::configured_router(
                db.clone(),
            ));
            let app =
                operator_routes::mount_configured(app, db.clone(), &|key| std::env::var_os(key))?;
            let app = app.merge(oteryn_minigames::collection::configured_router(db.clone()));
            let app = app.merge(oteryn_atlas::bestiary::web::configured_router(
                db.clone(),
                oteryn_wiki::places::sample_catalog_enabled(),
            ));
            #[cfg(not(test))]
            let listener = tokio::net::TcpListener::bind(config.bind).await?;
            #[cfg(test)]
            let listener = match test_listener {
                Some((listener, _)) => listener,
                None => tokio::net::TcpListener::bind(config.bind).await?,
            };
            tracing::info!(bind = %listener.local_addr()?, environment = ?config.environment, "serving");
            let app = app.merge(
                oteryn_atlas::delivery::configured_router(db.clone())
                    .layer(axum::Extension(wiki_links)),
            );
            let app = oteryn_community::today::configured_mount(app, db.clone())?;
            let mut navigation = oteryn_ui::Registry::default();
            let login = oteryn_identity::login::enabled();
            navigation.login = login;
            let delivery = registration_delivery::ready();
            navigation.registration = login && delivery;
            navigation.account = true; // /account is always mounted.
            use oteryn_ui::panels::{Entry, Panel, Permission};
            for (enabled, route, label) in [
                (
                    email_change_enabled,
                    "account/security/email",
                    "panel-email",
                ),
                (export_enabled, "account/privacy/export", "panel-export"),
                (
                    true, // The owner check also allows existing closure history.
                    "account/privacy/delete",
                    "panel-delete",
                ),
            ] {
                navigation.panels.register(
                    enabled,
                    Entry {
                        panel: Panel::Player,
                        route,
                        label,
                        permission: Permission::AccountOwner,
                    },
                );
            }
            oteryn_identity::navigation::register_identity_panel(&mut navigation.panels);
            oteryn_identity::navigation::register(&mut navigation);
            oteryn_characters::navigation::register(&mut navigation);
            oteryn_characters::overview::register_navigation(&mut navigation);
            oteryn_store::navigation::register(&mut navigation);
            oteryn_store::web_orders::register(&mut navigation.panels);
            oteryn_content::navigation::register(&mut navigation);
            oteryn_wiki::navigation::register(&mut navigation);
            oteryn_community::navigation::register(&mut navigation);
            oteryn_stats::navigation::register(&mut navigation);
            oteryn_atlas::navigation::register(&mut navigation);
            oteryn_minigames::navigation::register(&mut navigation);
            oteryn_hirelings::navigation::register(&mut navigation);
            oteryn_playerdata::navigation::register(&mut navigation);
            oteryn_payments::navigation::register(&mut navigation);
            oteryn_support::navigation::register(&mut navigation);
            oteryn_bazaar::navigation::register(
                &mut navigation,
                bazaar.is_some(),
                oteryn_bazaar::activity::enabled(),
            );
            oteryn_web::entry_points::register(&mut navigation);
            let app = app.merge(oteryn_forum::router(db.clone(), &mut navigation)?);
            let app = app.merge(code_routes::configured(db.clone())?);
            let mut seo = oteryn_web::seo::Seo::new(&origin, production)?;
            seo.register_public(true, "")?;
            let public = navigation.chrome("en", "/", oteryn_ui::Account::Anonymous);
            // Content-backed routes such as Rules and Wiki are indexed by their publication readers.
            for section in [
                "news",
                "events",
                "faq",
                "today",
                "calculators",
                "wiki-places",
                "worlds",
                "online",
                "rankings",
                "guilds",
                "houses",
                "deaths",
                "characters",
                "world-stats",
                "guild-stats",
                "growth-rankings",
                "compare",
                "stats-readiness",
                "downloads",
                "start",
            ] {
                if let Some(route) = public
                    .link(section)
                    .and_then(|link| link.url.strip_prefix("/en/"))
                {
                    seo.register_public(true, route)?;
                }
            }
            let app = app.merge(oteryn_web::seo::router_with_wiki(seo, move |page| {
                let wiki = wiki_sitemap.clone();
                async move { wiki.sitemap(page).await }
            }));
            let app = app.layer(axum::middleware::from_fn_with_state(
                oteryn_web::chrome::Shell {
                    registry: navigation.clone(),
                    sessions: oteryn_web::session::SessionLayer::new(db.clone()),
                },
                staff_host::shell,
            ));
            let export_pool = db.clone();
            let app = app.layer(axum::Extension(vec![
                oteryn_web::chrome::OwnerLink {
                    route: "account/privacy/export",
                    allows: std::sync::Arc::new(move |account, headers| {
                        let pool = export_pool.clone();
                        Box::pin(async move {
                            export_http::link_available(
                                &pool,
                                headers,
                                account,
                                password_confirmation,
                            )
                            .await
                        })
                    }),
                },
                account_lifecycle_http::deletion_link(
                    closure.terminations.clone(),
                    oteryn_identity::navigation::game_closure_enabled(),
                ),
            ]));
            let app = if let Some(dashboard) =
                oteryn_admin::web::configured_dashboard_link(db.clone())?
            {
                app.layer(axum::Extension(dashboard))
            } else {
                app
            };
            let app = oteryn_support::appeals::with_browser_deadline(app);
            let app = oteryn_admin::support::web::with_browser_deadline(app);
            // Internal-only exports stay off the public and native listeners.
            // Apply browser configuration after all public modules are merged.
            let app = oteryn_web::register::configured(app);
            let app = registration_delivery::admission(app, delivery, login);
            let app = with_proxy_policy(app, db.clone(), proxies);
            let app = match turnstile {
                Some(verifier) => app.layer(axum::Extension(verifier)),
                None => app,
            };
            let (public_app, app) =
                coin_listener_apps(app, oteryn_wallet::wire::configured_router(db.clone()));
            let app = app.merge(coin_purchases::configured_intent_router(db.clone()));
            // The Game analytics wire is served on the internal listener only.
            let app = app.merge(analytics_wire);
            let public_app = oteryn_minigames::with_browser_deadlines(public_app);
            let app = app.merge(oteryn_support::sanctions::export::configured_router(
                db.clone(),
            ));
            let app = app.merge(oteryn_identity::security_revocations::configured_router(
                db.clone(),
            ));
            let app = app.merge(oteryn_store::loyalty::stream::http::configured_router(
                db.clone(),
            ));
            let app = match lcfa {
                Some(lcfa) => app.merge(lcfa),
                None => app,
            };
            // Catalogue publications from the running servers: testing and
            // pre-production only, default off, internal listener only.
            let app = app.merge(oteryn_world::catalog::push::configured_router(db.clone())?);
            // Game-facing internal routes, each behind its own default-off flag
            // and client identity; composition and variables in game_routes.rs.
            let app = game_routes.mount(app);
            #[cfg(test)]
            record_route_registrations("internal", &app)?;
            let public_app = public_app.merge(readiness::worker_route(db.clone()));
            let public_app = staff_host::configured(oteryn_web::secure_public(public_app))?;
            let public_app = if let Some(path) = route_report {
                let mut routers = vec![format!("{public_app:?}")];
                routers.extend(fallback_routes.filter(|snapshot| !snapshot.is_empty()));
                std::fs::write(
                    path,
                    serde_json::to_vec(&serde_json::json!({
                        "routers": routers,
                        "legacy": oteryn_web::redirects::MAPPINGS,
                        "mfaLoginRewrite": routers.len() > 1,
                    }))?,
                )?;
                observe_route_matches(public_app)
                    .layer(axum::middleware::from_fn(report_route_match))
            } else {
                public_app
            };
            #[cfg(test)]
            record_route_registrations("public", &public_app)?;
            let email_readiness_pool = db.clone();
            let (public_app, app) = oteryn_web::observability::instrument(public_app, app, db);
            let internal_listener =
                internal_tls::start(app, game_ingress, internal_tls_config, receiver.clone())
                    .await?;
            // Outside every public route, fallback and header layer; the native
            // listener serves a clone. The internal Game wire is left alone.
            let app = oteryn_web::test_notice::apply(public_app, config.test_server_notice)
                .layer(axum::Extension(
                    oteryn_admin::operations::AccountExportReachable(export_enabled),
                ))
                .layer(axum::Extension(
                    oteryn_admin::operations::InternalListenerRunning(internal_listener.is_some()),
                ))
                .layer(axum::Extension(
                    oteryn_admin::operations::InternalRoutingAccepted(internal_routing_accepted),
                ));
            let native = drain::Native::default();
            let native_host = native_host::NativeHost::from_env()?;
            let native_listener = {
                let app = native_host::apply(native.track(app.clone()), native_host);
                oteryn_gameauth::devices::tls::start(app.clone()).await?
            };
            let native_accept = native_listener.as_ref().map(|task| task.abort_handle());
            #[cfg(test)]
            if native_listener.is_some() {
                record_route_registrations("native", &app)?;
            }
            let app = app.into_make_service_with_connect_info::<std::net::SocketAddr>();
            let mut private_listeners = register_private_listeners(
                [
                    ("internal-mtls", internal_listener),
                    ("native-tls", native_listener),
                ],
                admission_listener,
            );
            let shutdown = shutdown_signal()?;
            use oteryn_identity::email_change::readiness as email_readiness;
            let email_presence =
                email_readiness::configured_web_origin(|key| std::env::var(key).ok())
                    .filter(|_| email_change_enabled)
                    .map(|origin| {
                        email_readiness::Presence::start(
                            email_readiness_pool,
                            email_readiness::Role::Web,
                            origin,
                        )
                    });
            let public = async move {
                axum::serve(listener, app)
                    .with_graceful_shutdown(drain::stopped(receiver))
                    .await
            };
            tokio::pin!(public);
            let outcome = tokio::select! {
                result = supervise_private_listeners(&mut private_listeners, async move {
                    shutdown.await;
                    Ok(())
                }) => result,
                result = &mut public => return result.map_err(Into::into),
            };
            drop(email_presence);
            drop(stop);
            if let Some(accept) = native_accept {
                accept.abort();
            }
            let finish = async {
                let (_, result, _closed) = tokio::join!(
                    async { while private_listeners.join_next().await.is_some() {} },
                    public,
                    native.finish()
                );
                result
            };
            match tokio::time::timeout(oteryn_gateway::SHUTDOWN_DEADLINE, finish).await {
                Ok(result) => result?,
                Err(_) => tracing::warn!("listener drain deadline reached"),
            }
            outcome?;
        }
    }
    Ok(())
}

fn shutdown_signal() -> std::io::Result<impl std::future::Future<Output = ()>> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        Ok(async move {
            tokio::select! {
                _ = terminate.recv() => {},
                _ = interrupt.recv() => {},
            }
        })
    }
    #[cfg(not(unix))]
    Ok(async {
        let _ = tokio::signal::ctrl_c().await;
    })
}

// A testing-only witness for the pattern selected by Axum, including after
// the MFA rewrite. The captured value is a registration, never a request URI.
#[derive(Clone, Default)]
struct RouteMatch(std::sync::Arc<std::sync::OnceLock<axum::http::HeaderValue>>);

fn observe_route_matches(app: axum::Router) -> axum::Router {
    app.route_layer(axum::middleware::from_fn(
        |request: axum::extract::Request, next: axum::middleware::Next| async move {
            if let Some(witness) = request.extensions().get::<RouteMatch>()
                && let Some(path) = request.extensions().get::<axum::extract::MatchedPath>()
                && let Ok(value) = path.as_str().parse()
            {
                let _ = witness.0.set(value);
            }
            next.run(request).await
        },
    ))
}

async fn report_route_match(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let witness = RouteMatch::default();
    request.extensions_mut().insert(witness.clone());
    let mut response = next.run(request).await;
    if let Some(pattern) = witness.0.get() {
        response
            .headers_mut()
            .insert("x-portal-e2e-matched-route", pattern.clone());
    }
    response
}

#[cfg(test)]
fn record_route_registrations(name: &str, router: &axum::Router) -> std::io::Result<()> {
    if let Some(dir) = std::env::var_os("FLAG_BOUNDARY_ROUTE_DIR") {
        std::fs::write(std::path::Path::new(&dir).join(name), format!("{router:?}"))?;
    }
    Ok(())
}

type ListenerCompletion = (
    &'static str,
    Result<std::io::Result<()>, tokio::task::JoinError>,
);

struct AccountJournal(sqlx::PgPool);

impl export::JournalSource for AccountJournal {
    fn snapshot(&self, owner: uuid::Uuid) -> export::JournalSnapshotFuture<'_> {
        Box::pin(async move {
            oteryn_playerdata::journal_export::export_snapshot(&self.0, owner)
                .await
                .map_err(|_| export::JournalSourceError)
        })
    }
}

fn account_export_router(
    pool: sqlx::PgPool,
    config: export::ExportConfig,
    password_confirmation: bool,
) -> axum::Router {
    let router =
        export_http::configured_router(pool.clone(), config.clone(), password_confirmation);
    if config.enabled
        && std::env::var(oteryn_playerdata::journal_export::ENABLED).as_deref() == Ok("true")
    {
        router.layer(axum::Extension(export::JournalExportSource(
            std::sync::Arc::new(AccountJournal(pool)),
        )))
    } else {
        router
    }
}

#[cfg(test)]
#[tokio::test]
async fn journal_export_router_delivers_qualified_opt_in() -> Result<(), Box<dyn std::error::Error>>
{
    use axum::{
        body::Body,
        extract::ConnectInfo,
        http::{Request, StatusCode, header},
    };
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    const FLAG: &str = oteryn_playerdata::journal_export::ENABLED;
    const CHILD: &str = "PORTAL_TEST_JOURNAL_EXPORT_ROUTER";
    if std::env::var_os(CHILD).is_none() {
        for enabled in ["true", "false"] {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "journal_export_router_delivers_qualified_opt_in"])
                .env(CHILD, "1")
                .env(FLAG, enabled)
                .env("OTERYN_ACCOUNT_EXPORT_ENABLED", "true")
                .env("OTERYN_ACCOUNT_CREDENTIALS", "false")
                .status()?;
            assert!(result.success());
        }
        return Ok(());
    }
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let (pool, admin, schema) = privacy_web::test_support::database(&url).await?;
    let owner: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('journal-router@example.invalid','!fixture','active','en',now()) RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    let token = "a".repeat(64);
    let csrf = "c".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until,authorization_generation)
         SELECT $1,id,$3,'journal export router fixture',now()+interval '1 hour',now()+interval '1 day',now()+interval '5 minutes',native_security_generation
         FROM accounts WHERE id=$2",
    ).bind(Sha256::digest(token.as_bytes()).to_vec()).bind(owner).bind(&csrf).execute(&pool).await?;
    let app = account_export_router(pool.clone(), export::ExportConfig::configured(), false);
    let request = |method, path: &str, valid_csrf| {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::COOKIE, format!("__Host-oteryn_session={token}"))
            .extension(ConnectInfo(std::net::SocketAddr::from((
                [192, 0, 2, 1],
                1000,
            ))));
        if valid_csrf {
            request = request.header("x-csrf-token", &csrf);
        }
        request.body(Body::empty())
    };
    let enabled = std::env::var(FLAG).as_deref() == Ok("true");
    for (language, label) in [("en", "with Game journal"), ("pl", "z dziennikiem gry")] {
        let path = format!("/{language}/account/privacy/export");
        let response = app.clone().oneshot(request("GET", &path, false)?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 65_536).await?;
        let html = std::str::from_utf8(&body)?;
        assert_eq!(
            html.contains(&format!("formaction=\"{path}?include_journal=true\"")),
            enabled
        );
        assert_eq!(html.contains(label), enabled);
    }
    let path = "/en/account/privacy/export?include_journal=true";
    if enabled {
        let refused = app.clone().oneshot(request("POST", path, false)?).await?;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let download = app.clone().oneshot(request("POST", path, true)?).await?;
        assert_eq!(download.status(), StatusCode::OK);
        assert!(download.headers().contains_key(header::CONTENT_DISPOSITION));
        let body = axum::body::to_bytes(download.into_body(), 262_144).await?;
        let document: serde_json::Value = serde_json::from_slice(&body)?;
        for (family, section) in [("g9", "hunts"), ("g10", "items"), ("g11", "stamina")] {
            assert_eq!(
                document["journal"][family][section]["availability"],
                "unavailable"
            );
        }
    } else {
        let response = app.oneshot(request("POST", path, true)?).await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    privacy_web::test_support::close(pool, admin, schema).await?;
    Ok(())
}

fn register_private_listeners(
    handles: [(&'static str, Option<tokio::task::JoinHandle<()>>); 2],
    admission: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
) -> tokio::task::JoinSet<ListenerCompletion> {
    let mut listeners = tokio::task::JoinSet::new();
    for (name, handle) in handles {
        if let Some(handle) = handle {
            listeners.spawn(async move { (name, handle.await.map(|()| Ok(()))) });
        }
    }
    if let Some(admission) = admission {
        listeners.spawn(async move { ("admission", admission.await) });
    }
    listeners
}

async fn supervise_private_listeners(
    listeners: &mut tokio::task::JoinSet<ListenerCompletion>,
    server: impl std::future::Future<Output = std::io::Result<()>>,
) -> Result<(), Box<dyn std::error::Error>> {
    tokio::select! {
        result = listeners.join_next(), if !listeners.is_empty() => {
            Err(listener_stopped(result).into())
        }
        result = server => { result?; Ok(()) }
    }
}

fn listener_stopped(result: Option<Result<ListenerCompletion, tokio::task::JoinError>>) -> String {
    match result {
        Some(Ok((name, result))) => {
            format!("{name} private listener stopped unexpectedly: {result:?}")
        }
        other => format!("private listener supervisor stopped unexpectedly: {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn light_theme_tiles_use_contrast_tested_surfaces() -> Result<(), Box<dyn std::error::Error>> {
        let css = include_str!("../../../static/css/tokens.css");
        for scope in [
            ":root:not([data-theme=\"dark\"]) {",
            "[data-theme=\"light\"] {",
        ] {
            let (_, declarations) = css.split_once(scope).ok_or(scope)?;
            let (declarations, _) = declarations.split_once('}').ok_or(scope)?;
            for pair in [
                "--op-tile-hi: var(--op-raised);",
                "--op-tile-lo: var(--op-surface);",
            ] {
                assert!(declarations.contains(pair), "{scope} is missing {pair}");
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn serve_graceful_shutdown_handles_container_signals() -> Result<(), Box<dyn std::error::Error>>
    {
        use rustix::process::{Signal, getpid, kill_process};

        const SIGNAL: &str = "PORTAL_TEST_SERVE_SHUTDOWN_SIGNAL";
        if let Ok(signal) = std::env::var(SIGNAL) {
            let signal = match signal.as_str() {
                "TERM" => Signal::TERM,
                "INT" => Signal::INT,
                _ => return Err(format!("unexpected shutdown signal: {signal}").into()),
            };
            return tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(async move {
                    let shutdown = shutdown_signal()?;
                    tokio::pin!(shutdown);
                    // Poll the listener before sending a process-wide signal.
                    tokio::select! {
                        biased;
                        () = &mut shutdown => return Err("shutdown resolved before a signal".into()),
                        () = std::future::ready(()) => {}
                    }
                    kill_process(getpid(), signal)?;
                    tokio::time::timeout(std::time::Duration::from_secs(5), shutdown).await?;
                    Ok(())
                });
        }
        for signal in ["TERM", "INT"] {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "tests::serve_graceful_shutdown_handles_container_signals",
                ])
                .env(SIGNAL, signal)
                .env("PATH", "")
                .status()?;
            assert!(
                status.success(),
                "serve did not handle SIG{signal}: {status}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn all_private_listener_completions_are_supervised()
    -> Result<(), Box<dyn std::error::Error>> {
        for name in [
            "league",
            "bazaar",
            "account-closure",
            "internal-mtls",
            "native-tls",
        ] {
            let handle = tokio::spawn(async {});
            let mut tasks = tokio::task::JoinSet::new();
            tasks.spawn(async move { (name, handle.await.map(|()| Ok(()))) });
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                supervise_private_listeners(&mut tasks, std::future::pending()),
            )
            .await?;
            let error = result
                .err()
                .ok_or("a stopped listener must fail serve")?
                .to_string();
            assert!(error.contains(name));
            assert!(error.contains("stopped unexpectedly"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn production_admission_registration_preserves_termination_cause()
    -> Result<(), Box<dyn std::error::Error>> {
        for panic in [false, true] {
            let admission = tokio::spawn(async move {
                assert!(!panic, "admission task panic");
                Err(std::io::Error::other("admission serve failed"))
            });
            let mut listeners = register_private_listeners(
                [("internal-mtls", None), ("native-tls", None)],
                Some(admission),
            );
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                supervise_private_listeners(&mut listeners, std::future::pending()),
            )
            .await?;
            let error = result
                .err()
                .ok_or("serve accepted admission termination")?
                .to_string();
            assert!(error.contains("admission"));
            assert!(error.contains(if panic {
                "admission task panic"
            } else {
                "admission serve failed"
            }));
        }
        Ok(())
    }

    #[test]
    fn roles_parse_with_serve_as_default() {
        assert_eq!(parse_role(None), Some(Role::Serve));
        assert_eq!(parse_role(Some("migrate")), Some(Role::Migrate));
        assert_eq!(
            parse_role(Some("install-legal-pages")),
            Some(Role::InstallLegalPages)
        );
        assert_eq!(
            parse_role(Some("publish-legal-edition")),
            Some(Role::PublishLegalEdition)
        );
        assert_eq!(parse_role(Some("worker")), Some(Role::Worker));
        assert_eq!(parse_role(Some("drop-database")), None);
    }

    #[test]
    fn publish_legal_edition_requires_explicit_approval_and_reads_markdown()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write;

        let mut body = tempfile::NamedTempFile::new()?;
        let markdown = "# Regulamin Oteryn\n\nWarunki świadczenia usług.";
        body.write_all(markdown.as_bytes())?;
        let actor = uuid::Uuid::now_v7();
        let mut args: Vec<OsString> = [
            "--slug",
            "terms-of-service",
            "--locale",
            "pl",
            "--title",
            "Regulamin Oteryn",
            "--version",
            "test-v1",
            "--effective",
            "2026-11-23",
            "--body-file",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        args.push(body.path().into());
        args.extend(["--actor".into(), actor.to_string().into()]);
        let mut approved_without_reason = args.clone();
        approved_without_reason.push("--final-approved".into());
        assert!(parse_legal_edition_args(approved_without_reason.into_iter()).is_err());
        args.extend([
            "--reason".into(),
            "Publish the approved legal edition".into(),
        ]);
        assert!(parse_legal_edition_args(args.iter().cloned()).is_err());
        args.push("--final-approved".into());
        let (parsed_actor, edition) = parse_legal_edition_args(args.iter().cloned())?;
        assert_eq!(parsed_actor, actor);
        assert_eq!(edition.body, markdown);
        assert_eq!(edition.reason, "Publish the approved legal edition");
        assert_eq!(edition.slug, "terms-of-service");
        assert_eq!(edition.locale, "pl");
        assert_eq!(edition.title, "Regulamin Oteryn");
        assert_eq!(edition.version, "test-v1");
        assert_eq!(edition.effective, "2026-11-23");
        args.push("--final-approved".into());
        assert!(parse_legal_edition_args(args.into_iter()).is_err());
        Ok(())
    }
}

mod admin_cli;
mod bootstrap_intent;
mod check_config;
mod coin_purchases;
mod drain;
mod featured_achievements;
mod first_admin_cli;
mod game_ingress;
mod game_login;
mod game_routes;
mod gateway;
mod internal_tls;
mod native_host;
mod operator_routes;
mod oracle_migrations;
mod owner_surfaces;
mod readiness;
mod search_routes;
mod seed;
mod wallet_topup;
mod worker;
mod world_status;

#[path = "../../../crates/identity/src/login_http.rs"]
mod login_http;

#[path = "../../../crates/identity/src/credentials_http.rs"]
mod credentials_http;
#[path = "../../../crates/identity/src/email_change_http.rs"]
mod email_change_http;
#[path = "../../../crates/identity/src/export_http.rs"]
mod export_http;
#[cfg(test)]
#[path = "../../../crates/identity/src/mfa_test_db.rs"]
pub(crate) mod identity_test_db;
#[path = "../../../crates/identity/src/passkeys_http.rs"]
mod passkeys_http;
#[path = "../../../crates/identity/src/privacy_web.rs"]
mod privacy_web;
#[path = "../../../crates/identity/src/profile_http.rs"]
mod profile_http;
#[path = "../../../crates/identity/src/reset_delivery.rs"]
mod reset_delivery;
#[path = "../../../crates/identity/src/reset_http.rs"]
mod reset_http;
#[path = "../../../crates/identity/src/sessions_http.rs"]
mod sessions_http;
#[path = "../../../crates/store/src/web_payments.rs"]
mod shop_web;

#[path = "../../../crates/identity/src/mfa_http.rs"]
mod mfa_http;
mod staff_host;

mod registration_delivery;

#[path = "../../../crates/identity/src/account_lifecycle_http.rs"]
mod account_lifecycle_http;

mod account_closure;

mod catalog_cli;
mod closure_reconcile_cli;
mod code_routes;
mod game_route_cli;
mod puzzles_cli;
mod refund_reconcile_cli;
mod retention_archive_cli;

#[cfg(test)]
mod browser_configuration_tests {
    #[test]
    fn serve_mounts_both_staff_publication_routes_via_shared_configuration()
    -> Result<(), &'static str> {
        let (_, serve) = include_str!("main.rs")
            .split_once("async fn run(role: Role)")
            .ok_or("missing serve composition")?;
        let (serve, _) = serve
            .split_once("\ntype ListenerCompletion")
            .ok_or("missing listener boundary")?;
        assert!(serve.contains(
            "operator_routes::mount_configured(app, db.clone(), &|key| std::env::var_os(key))"
        ));
        let routes = include_str!("operator_routes.rs");
        assert!(routes.contains("mount(app, pool, puzzles, fixed_sets, lookup)"));
        for (factory, permission) in [
            ("puzzles::publication_router", "Permission::PublishWiki"),
            (
                "fixed_sets::configured_operator_routes",
                "Permission::ActivateStoreCatalog",
            ),
        ] {
            assert!(routes.contains(factory));
            assert!(routes.contains(permission));
        }
        Ok(())
    }

    #[test]
    fn serve_applies_the_test_server_notice_before_the_native_listener() -> Result<(), &'static str>
    {
        let (_, serve) = include_str!("main.rs")
            .split_once("async fn run(role: Role)")
            .ok_or("missing serve composition")?;
        let (serve, _) = serve
            .split_once("devices::tls::start(app.clone())")
            .ok_or("missing native listener")?;
        assert!(
            serve.contains("oteryn_web::test_notice::apply(public_app, config.test_server_notice)")
        );
        Ok(())
    }

    #[test]
    fn csrf_configuration_wraps_coin_and_moderation_routes() {
        let source = include_str!("main.rs");
        let composition = source
            .split_once("async fn run(role: Role)")
            .and_then(|(_, rest)| rest.split_once("\ntype ListenerCompletion"))
            .map_or("", |(body, _)| body);
        let configuration = composition
            .find("let app = oteryn_web::register::configured(app);")
            .unwrap_or_default();
        for route in [
            "coin_purchases::configured_router",
            "oteryn_bazaar::moderation::web::configured_router",
        ] {
            assert!(composition.find(route).is_some_and(|at| at < configuration));
        }
        assert!(
            composition
                .find("coin_listener_apps(app,")
                .is_some_and(|at| at > configuration)
        );
    }

    #[test]
    fn serve_mounts_staff_puzzle_publication_under_publish_wiki() -> Result<(), &'static str> {
        let (_, serve) = include_str!("main.rs")
            .split_once("async fn run(role: Role)")
            .ok_or("missing serve composition")?;
        let (serve, _) = serve
            .split_once("\ntype ListenerCompletion")
            .ok_or("missing listener boundary")?;
        assert!(serve.contains("operator_routes::mount_configured(app, db.clone(),"));
        Ok(())
    }

    #[test]
    fn serve_mounts_both_staff_publication_routes_under_their_permissions()
    -> Result<(), &'static str> {
        let (_, serve) = include_str!("main.rs")
            .split_once("async fn run(role: Role)")
            .ok_or("missing serve composition")?;
        let (serve, _) = serve
            .split_once("\ntype ListenerCompletion")
            .ok_or("missing listener boundary")?;
        assert!(serve.contains("operator_routes::mount_configured(app, db.clone()"));
        assert!(
            include_str!("operator_routes.rs")
                .contains("mount(app, pool, puzzles, fixed_sets, lookup)")
        );
        for (routes, factory, permission) in [
            (
                include_str!("operator_routes.rs"),
                "puzzles::publication_router",
                "Permission::PublishWiki",
            ),
            (
                include_str!("operator_routes.rs"),
                "fixed_sets::configured_operator_routes",
                "Permission::ActivateStoreCatalog",
            ),
        ] {
            assert!(routes.contains(factory));
            assert!(routes.contains(permission));
        }
        Ok(())
    }
}

#[cfg(test)]
mod large_pages_tests;

fn admin_and_pass_routes(
    pool: sqlx::PgPool,
) -> Result<(axum::Router, axum::Router), Box<dyn std::error::Error>> {
    let (pass, publication_mounted) = oteryn_minigames::pass::web::configured_router(pool.clone());
    Ok((
        oteryn_admin::web::configured_router(pool, publication_mounted)?,
        pass,
    ))
}

fn support_routes(
    pool: sqlx::PgPool,
    origin: &str,
    profiles: oteryn_support::sanctions::enforcement::Profiles,
) -> Result<axum::Router, Box<dyn std::error::Error>> {
    use oteryn_support::sanctions::enforcement::Profile;

    let support = oteryn_support::tickets::configured_support_router_with_enforcement(
        pool.clone(),
        origin,
        profiles,
    )?;
    if !(profiles.enabled(Profile::Mute) || profiles.enabled(Profile::Jail))
        || std::env::var("PORTAL_GAME_ENFORCEMENT_ENABLED").as_deref() != Ok("true")
    {
        return Ok(support);
    }
    Ok(support.merge(
        oteryn_admin::web::configured_enforcement_confirmation_guard(
            credentials_http::enforcement_confirmation_routes(pool.clone()),
            pool,
        )?,
    ))
}

/// Last browser composition layer shares one validated policy across module adapters.
fn with_proxy_policy(
    app: axum::Router,
    pool: sqlx::PgPool,
    proxies: oteryn_web::ratelimit::TrustedProxies,
) -> axum::Router {
    let mut limiter = oteryn_web::ratelimit::RateLimiter::new(pool);
    limiter.trusted_proxies = proxies;
    app.layer(axum::middleware::from_fn_with_state(
        limiter,
        oteryn_web::ratelimit::supply,
    ))
}
#[cfg(test)]
mod audit_l9_tests;

#[cfg(test)]
#[path = "../../../crates/admin/src/test_staff.rs"]
pub mod test_staff;

/// Capture the shared public/native router before adding internal coin exports.
fn coin_listener_apps(app: axum::Router, coins: axum::Router) -> (axum::Router, axum::Router) {
    let public = app.clone();
    (public, app.merge(coins))
}

#[cfg(test)]
#[path = "coin_listener_tests.rs"]
mod coin_listener_tests;
#[cfg(test)]
#[path = "../../../test-support/rate_clock.rs"]
mod rate_clock;
