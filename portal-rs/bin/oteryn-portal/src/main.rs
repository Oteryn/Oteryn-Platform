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

fn check_image(directory: &Path) -> ExitCode {
    if !directory.is_dir() {
        eprintln!(
            "image check failed: {} is not a static directory",
            directory.display()
        );
        return ExitCode::FAILURE;
    }

    // The shared chrome and portal home use these packaged stylesheets.
    for stylesheet in [
        "css/tokens.css",
        "css/components.css",
        "css/home.css",
        "thais/shell.css",
        "thais/interior.css",
        "thais/home.css",
    ] {
        let path = directory.join(stylesheet);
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
        let directory = std::env::var("OTERYN_STATIC_DIR").unwrap_or_else(|_| "/app/static".into());
        return check_image(Path::new(&directory));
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
    if std::env::args().nth(1).as_deref() == Some("commerce-refunds-reconcile") {
        return refund_reconcile_cli::main().await;
    }
    if std::env::args().nth(1).as_deref() == Some("migrate") && std::env::args_os().nth(2).is_some()
    {
        eprintln!("usage: oteryn-portal migrate");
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

const PUBLISH_LEGAL_USAGE: &str = "usage: oteryn-portal publish-legal-edition --actor <account uuid> --slug <terms-of-service|privacy-policy|cookie-policy> --locale <en|pl> --title <text> --body-file <path> --version <v> --effective <YYYY-MM-DD> --final-approved";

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
                | "--effective",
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

async fn check_signup_legal(
    db: &sqlx::PgPool,
    allow_empty_schema: bool,
) -> Result<(), sqlx::Error> {
    // A first installation must create the legal tables before editions can be published.
    if allow_empty_schema
        && sqlx::query_scalar::<_, bool>(
            "SELECT current_schema() IS NOT NULL
             AND to_regclass('_sqlx_migrations') IS NULL
             AND to_regclass('pages') IS NULL
             AND NOT EXISTS (
               SELECT 1 FROM pg_catalog.pg_class c
               JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
               WHERE n.nspname = current_schema()
             )",
        )
        .fetch_one(db)
        .await?
    {
        tracing::info!("empty portal schema; first installation may proceed");
        return Ok(());
    }
    oteryn_web::register::check_live_signup(db).await?;
    tracing::info!("signup legal editions ready in both locales");
    Ok(())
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
    let db = oteryn_web::session::configured_pool(config.database_url())?;
    if matches!(role, Role::Worker) {
        return worker::run(db).await;
    }
    match role {
        Role::Migrate => {
            // An installed predecessor helper can still call the same migrate command.
            if std::env::var_os("OTERYN_ORACLE_DEPLOY_IMAGE").is_some() {
                check_signup_legal(&db, true).await?;
            }
            oteryn_db::migrate(&db).await?;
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
        Role::CheckSignupLegal | Role::CheckSignupLegalUpgrade => {
            check_signup_legal(&db, role == Role::CheckSignupLegalUpgrade).await?;
        }
        Role::Worker => {
            tracing::info!("worker started");
            tokio::signal::ctrl_c().await?;
        }
        Role::Serve => {
            use oteryn_identity::abuse::turnstile::Verifier;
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
            let admission_listener = game_login::start_admission_listener(db.clone()).await?;
            let static_dir =
                std::env::var("OTERYN_STATIC_DIR").unwrap_or_else(|_| "static".to_owned());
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
            let app = app.merge(oteryn_downloads::router(
                db.clone(),
                oteryn_downloads::FeatureFlags {
                    downloads: std::env::var("OTERYN_DOWNLOADS_ENABLED")
                        .is_ok_and(|value| value == "true"),
                },
            ));
            let app = app.merge(oteryn_community::profiles::configured_router(db.clone()));
            let app = app.merge(oteryn_community::rankings::configured_router(db.clone()));
            let app = app.merge(oteryn_wiki::calculators::configured_router(db.clone()));
            let app = app.merge(oteryn_community::party::configured_router(db.clone())?);
            let origin = std::env::var("OTERYN_PUBLIC_ORIGIN")
                .unwrap_or_else(|_| "http://localhost:3000".to_owned());
            let production = std::env::var("OTERYN_ENV").is_ok_and(|value| value == "production");
            let app = app.merge(oteryn_admin::console::configured_router(db.clone())?);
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
            let app = app.merge(oteryn_admin::staff_invites::router(
                db.clone(),
                registration_delivery::staff_invite_key(&db),
            )?);
            let app = app.merge(oteryn_admin::status::configured_router(db.clone())?);
            let app = app.merge(oteryn_downloads::admin::configured_router(db.clone())?);
            let app = app.merge(oteryn_admin::analytics::configured_router(db.clone())?);
            let app = app.merge(oteryn_admin::operations::configured_router(db.clone())?);
            let app = app.merge(oteryn_admin::console::access::configured_router(
                db.clone(),
            )?);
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
            let app = app.merge(oteryn_admin::web::configured_router(db.clone())?);
            let app = app.merge(oteryn_store::web_orders::mount(db.clone()));
            let app = app.merge(coin_purchases::configured_router(db.clone()));
            let wiki_entities =
                oteryn_wiki::entities::EntityState::configured(db.clone(), catalog_ready.clone());
            let wiki_entities_enabled = wiki_entities.enabled();
            let wiki_catalog = wiki_entities.catalog().cloned();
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
