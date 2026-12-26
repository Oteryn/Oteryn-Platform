//! Parse one container's settings before opening sockets or starting background work.
use oteryn_gameauth::admission;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use std::{ffi::OsString, net::SocketAddr, process::ExitCode};

#[derive(Default)]
struct Diagnostics(Vec<&'static str>);

impl Diagnostics {
    fn require(&mut self, valid: bool, names: &'static str) {
        if !valid {
            self.0.push(names);
        }
    }

    fn flags(&mut self, names: &[&'static str]) {
        for &name in names {
            self.require(
                std::env::var_os(name).is_none_or(|raw| raw == "true" || raw == "false"),
                name,
            );
        }
    }

    fn gateway(&mut self) {
        self.require(
            crate::gateway::release_address().is_ok(),
            "GATEWAY_RELEASE_PORT",
        );
        match oteryn_gateway::config::Config::from_env() {
            Err(_) => self.0.push("OTERYN_PLATFORM_BASE_URL OTERYN_PLATFORM_SERVICE_TOKEN_FILE OTERYN_PLATFORM_ISSUER_CA_FILE GATEWAY_LISTEN_ADDR GATEWAY_NATIVE_LOGIN_ENABLED GATEWAY_NATIVE_PROTOCOL3_ENABLED GATEWAY_TRUSTED_PROXIES GATEWAY_NATIVE_ADMISSION_TIMEOUT GATEWAY_REQUEST_TIMEOUT"),
            Ok(config) => {
                self.require(config.listen.parse::<axum::http::uri::Authority>().is_ok_and(|a| !a.host().is_empty() && a.port_u16().is_some()), "GATEWAY_LISTEN_ADDR");
                self.require(!enabled("GATEWAY_NATIVE_PROTOCOL3_ENABLED") || (config.enabled && config.protocol3), "GATEWAY_NATIVE_LOGIN_ENABLED GATEWAY_NATIVE_PROTOCOL3_ENABLED OTERYN_ENV");
                self.require(oteryn_gateway::issuer::IssuerClient::from_config(&config).is_ok(), "OTERYN_PLATFORM_SERVICE_TOKEN_FILE OTERYN_PLATFORM_ISSUER_CA_FILE");
            }
        }
    }

    fn portal(&mut self, role: &str) {
        if let Err(error) = oteryn_core::Config::from_env() {
            use oteryn_core::ConfigError;
            self.0.push(match error {
                ConfigError::Missing(key) | ConfigError::Invalid { key, .. } => key,
                ConfigError::TestServerNoticeInProduction => "OTERYN_TEST_SERVER_NOTICE OTERYN_ENV",
            });
        }
        let db = std::env::var("OTERYN_DATABASE_URL")
            .ok()
            .and_then(|url| oteryn_web::session::configured_pool(&url).ok());
        self.require(db.is_some(), "OTERYN_DATABASE_URL");
        if role == "migrate" {
            return;
        }
        self.flags(&[
            "OTERYN_ADMIN_PANEL",
            "OTERYN_BAZAAR_ENABLED",
            "OTERYN_ACCOUNT_LOGIN",
            "OTERYN_ACCOUNT_MFA",
            "OTERYN_ACCOUNT_PASSWORD_RESET",
            "OTERYN_PAYMENTS_ENABLED",
            "OTERYN_WALLET_ENABLED",
            "OTERYN_REFUNDS_ENABLED",
            "OTERYN_RETENTION_ARCHIVE_ENABLED",
        ]);
        self.require(
            oteryn_bazaar::game::runtime::Config::from_env()
                .is_ok_and(|c| c.is_none_or(|v| v.current().is_ok())),
            "OTERYN_BAZAAR_ENABLED OTERYN_ENV",
        );
        self.require(
            oteryn_identity::reset::DeliveryConfig::configured().is_ok(),
            "OTERYN_ACCOUNT_PASSWORD_RESET OTERYN_RESET_DELIVERY_KEY OTERYN_SMTP_HOST",
        );
        if let Some(pool) = &db {
            self.require(crate::registration_delivery::register(&mut crate::worker::Registry::default(), pool.clone()).is_ok(),
                "OTERYN_SMTP_HOST OTERYN_SMTP_PORT OTERYN_SMTP_TLS_MODE OTERYN_SMTP_USERNAME OTERYN_SMTP_PASSWORD OTERYN_SMTP_FROM OTERYN_MAIL_FROM OTERYN_PUBLIC_ORIGIN");
        }
        if role == "worker" {
            use oteryn_identity::termination::retention_archive::{
                ArchiveKey, ENABLED_ENV, KEY_ENV,
            };
            self.require(
                !enabled(ENABLED_ENV)
                    || std::env::var(KEY_ENV).is_ok_and(|key| ArchiveKey::parse(&key).is_some()),
                "OTERYN_RETENTION_ARCHIVE_ENABLED OTERYN_RETENTION_ARCHIVE_KEY",
            );
            return;
        }
        self.flags(&[
            "OTERYN_TURNSTILE_ENABLED",
            "PORTAL_ADMIN_CONTROL_ENABLED",
            "GAME_AUTH_NATIVE_RUNTIME_STATUS_ENABLED",
            oteryn_gameauth::event_instances::ENABLED,
            "GAME_AUTH_NATIVE_EVIDENCE_ENABLED",
            oteryn_admin::ip_bans::FLAG,
            "OTERYN_LCFA_ENABLED",
            oteryn_admin::name_locks::FLAG,
            oteryn_store::premium::scroll_grants::FLAG,
            "OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED",
            "PORTAL_NATIVE_ADMISSIONS_ENABLED",
            admission::GRANTS_ENABLED,
            admission::PROTOCOL3_ENABLED,
            admission::RECOVERY_ENABLED,
            admission::REQUIRE_DEVICE_BINDING,
        ]);
        self.require(
            oteryn_identity::password::configure().is_ok(),
            "OTERYN_PASSWORD_HASH_CONCURRENCY",
        );
        self.require(oteryn_identity::abuse::turnstile::Verifier::from_env().is_ok(), "OTERYN_TURNSTILE_ENABLED OTERYN_TURNSTILE_SITE_KEY OTERYN_TURNSTILE_SECRET_KEY OTERYN_TURNSTILE_VERIFY_URL OTERYN_PUBLIC_ORIGIN");
        self.require(
            oteryn_web::ratelimit::TrustedProxies::configured().is_ok(),
            "TRUSTED_PROXIES OTERYN_TRUSTED_PROXY_MODE OTERYN_TRUSTED_TUNNEL_PEER",
        );
        self.require(
            oteryn_admin::web::PanelConfig::configured().is_ok(),
            "OTERYN_ADMIN_PANEL OTERYN_ADMIN_HOST",
        );
        if enabled("OTERYN_ADMIN_PANEL") {
            self.require(
                oteryn_admin::control_http::AgentIdentities::configured().is_ok(),
                "PORTAL_ADMIN_CONTROL_AGENTS_JSON",
            );
        }
        if !crate::game_routes::Configuration::parse_env().is_ok_and(|c| c.identities_valid()) {
            self.0.extend(
                oteryn_internal_api::identity_config::keys()
                    .filter(|k| std::env::var_os(k).is_some()),
            );
            self.0.push("PORTAL_GAME_ENFORCEMENT_PROFILES");
        }
        self.require(crate::internal_tls::Config::from_env().is_ok_and(|c| c.is_none_or(|v| v.server_config().is_ok())), "OTERYN_INTERNAL_TLS_BIND OTERYN_INTERNAL_TLS_CERT_FILE OTERYN_INTERNAL_TLS_KEY_FILE OTERYN_INTERNAL_TLS_CLIENT_CA_FILE");
        self.require(native_tls().is_ok(),"OTERYN_NATIVE_TLS_BIND OTERYN_NATIVE_TLS_CERT_FILE OTERYN_NATIVE_TLS_KEY_FILE OTERYN_NATIVE_TLS_MAX_CONNECTIONS");
        self.require(
            crate::native_host::NativeHost::from_env().is_ok(),
            "OTERYN_NATIVE_TLS_HOST",
        );
        if enabled("GAME_AUTH_NATIVE_RUNTIME_STATUS_ENABLED") {
            let runtime = oteryn_gameauth::runtime::configured_settings(|k| std::env::var(k).ok());
            self.require(runtime.enabled && !runtime.peers.is_empty(),
                "GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES GAME_AUTH_NATIVE_RUNTIME_STATUS_FRESHNESS_SECONDS GAME_AUTH_NATIVE_RUNTIME_STATUS_CLOCK_UNCERTAINTY_SECONDS GAME_AUTH_NATIVE_RUNTIME_STATUS_REQUESTS_PER_MINUTE");
        }
        if enabled(oteryn_gameauth::event_instances::ENABLED) {
            // Observations are accepted only against the runtime status they name.
            self.require(
                enabled("GAME_AUTH_NATIVE_RUNTIME_STATUS_ENABLED"),
                "GAME_AUTH_NATIVE_EVENT_INSTANCES_ENABLED GAME_AUTH_NATIVE_RUNTIME_STATUS_ENABLED",
            );
        }
        if enabled(oteryn_admin::ip_bans::FLAG) {
            let set = |name: &str| std::env::var(name).is_ok_and(|value| !value.is_empty());
            self.require(
                oteryn_admin::ip_bans::Settings::from_lookup(&|key| std::env::var(key).ok())
                    .is_ok()
                    && enabled("OTERYN_ADMIN_PANEL")
                    && enabled("OTERYN_ADMIN_CONSOLE")
                    && set(oteryn_support::sanctions::ip_bans::READER_IDENTITY)
                    && set(oteryn_support::sanctions::ip_bans::RESULTS_IDENTITY),
                "OTERYN_IP_BANS_ENABLED OTERYN_IP_BANS_POLICY_REVISION OTERYN_IP_BANS_READER_IDENTITY OTERYN_IP_BANS_RESULTS_IDENTITY OTERYN_ADMIN_PANEL OTERYN_ADMIN_CONSOLE",
            );
        }
        if enabled(oteryn_admin::name_locks::FLAG) {
            self.require(
                enabled("OTERYN_ADMIN_PANEL")
                    && enabled("OTERYN_ADMIN_CONSOLE")
                    && std::env::var(oteryn_admin::name_locks::IDENTITY)
                        .is_ok_and(|value| !value.is_empty()),
                "OTERYN_NAME_LOCK_STREAM_ENABLED OTERYN_NAME_LOCK_STREAM_IDENTITY OTERYN_ADMIN_PANEL OTERYN_ADMIN_CONSOLE",
            );
        }
        if enabled(oteryn_store::premium::scroll_grants::FLAG) {
            self.require(
                enabled("OTERYN_PREMIUM_ENABLED")
                    && std::env::var(oteryn_store::premium::scroll_grants::IDENTITY)
                        .is_ok_and(|value| !value.is_empty()),
                "OTERYN_PREMIUM_SCROLL_GRANTS_ENABLED OTERYN_PREMIUM_SCROLL_GRANTS_IDENTITY OTERYN_PREMIUM_ENABLED",
            );
        }
        if let Some(db) = db {
            self.issuer(&db);
        }
    }

    fn issuer(&mut self, db: &sqlx::PgPool) {
        let projection = oteryn_characters::overview::configured_projection();
        self.require(
            std::env::var_os("PORTAL_NATIVE_ADMISSION_BIND").is_none_or(|a| {
                a.to_str()
                    .and_then(|s| s.parse::<SocketAddr>().ok())
                    .is_some_and(|a| a.ip().is_loopback())
            }),
            "PORTAL_NATIVE_ADMISSION_BIND",
        );
        let Ok((issuance, config)) =
            crate::game_login::admission_settings(db, &projection, |k| std::env::var_os(k))
        else {
            self.0.push("PORTAL_GATEWAY_TOKEN_SHA256_FILE PORTAL_GATEWAY_PREVIOUS_TOKEN_SHA256_FILE PORTAL_NATIVE_ADMISSION_KEY_CUSTODY_FILE PORTAL_NATIVE_ADMISSION_KEY_WRAPPING_KEY_FILE PORTAL_NATIVE_RECOVERY_KEY_CUSTODY_FILE PORTAL_NATIVE_RECOVERY_KEY_WRAPPING_KEY_FILE");
            return;
        };
        self.require(
            !config.enabled || config.tokens.is_some(),
            "PORTAL_GATEWAY_TOKEN_SHA256_FILE",
        );
        self.require(
            config.budget_in_range(),
            "PORTAL_NATIVE_ADMISSION_REQUESTS_PER_MINUTE",
        );
        self.require(!enabled(admission::GRANTS_ENABLED) || (issuance.permitted() && issuance.signer.is_some() && issuance.runtime.enabled && !issuance.runtime.peers.is_empty() && projection.available()), "PORTAL_NATIVE_ADMISSIONS_ENABLED PORTAL_NATIVE_ADMISSION_GRANTS_ENABLED PORTAL_NATIVE_ADMISSION_GRANT_TTL_SECONDS PORTAL_NATIVE_ADMISSION_KEY_CUSTODY_FILE OTERYN_LCFA_ENABLED OTERYN_ENV");
        self.require(
            !enabled(admission::PROTOCOL3_ENABLED) || config.protocol3.is_some(),
            "PORTAL_NATIVE_PROTOCOL3_ENABLED PORTAL_NATIVE_ADMISSIONS_ENABLED OTERYN_ENV",
        );
        if enabled(admission::RECOVERY_ENABLED) {
            self.require(matches!(config.protocol3.map(|p| p.handles), Some(admission::Handles::On {..})) &&
                config.recovery.is_some_and(|r| r.signer.is_some()), "PORTAL_NATIVE_RECOVERY_ENABLED PORTAL_NATIVE_PROTOCOL3_ENABLED PORTAL_NATIVE_RECOVERY_HANDLE_LIFETIME_SECONDS PORTAL_NATIVE_RECOVERY_REQUIRE_DEVICE_BINDING PORTAL_NATIVE_RECOVERY_KEY_CUSTODY_FILE OTERYN_ENV");
        }
    }
}

fn enabled(name: &str) -> bool {
    std::env::var(name).as_deref() == Ok("true")
}

// The native transport exposes only a bind-and-serve entry point. Check its
// file set with the same owner-only key reader and TLS 1.3 certificate builder.
fn native_tls() -> Result<(), Box<dyn std::error::Error>> {
    let get = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    if let Some(raw) = get("OTERYN_NATIVE_TLS_MAX_CONNECTIONS") {
        let n = raw.parse::<usize>()?;
        if n.to_string() != raw || !(1..=4096).contains(&n) {
            return Err("invalid capacity".into());
        }
    }
    const KEY: &str = "OTERYN_NATIVE_TLS_KEY_FILE";
    match [
        get("OTERYN_NATIVE_TLS_BIND"),
        get("OTERYN_NATIVE_TLS_CERT_FILE"),
        get(KEY),
    ] {
        [None, None, None] => Ok(()),
        [Some(addr), Some(cert), Some(key)] => {
            addr.parse::<SocketAddr>()?;
            let key = PrivateKeyDer::from_pem_reader(oteryn_core::secret_file::open(KEY, &key)?)?;
            let chain = CertificateDer::pem_file_iter(cert)?.collect::<Result<Vec<_>, _>>()?;
            rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(chain, key)?;
            Ok(())
        }
        _ => Err("incomplete native TLS".into()),
    }
}

pub fn command(args: &[OsString]) -> ExitCode {
    let mut diagnostics = Diagnostics::default();
    match args {
        [role] if role == "gateway" => diagnostics.gateway(),
        [role] if role == "serve" || role == "worker" || role == "migrate" => {
            diagnostics.portal(&role.to_string_lossy())
        }
        _ => {
            eprintln!("usage: oteryn-portal check-config serve|worker|gateway|migrate");
            return 2.into();
        }
    }
    if diagnostics.0.is_empty() {
        ExitCode::SUCCESS
    } else {
        for names in diagnostics.0 {
            eprintln!("check {names}");
        }
        ExitCode::FAILURE
    }
}

#[tokio::test]
async fn dry_roles_collect_only_setting_names() -> Result<(), Box<dyn std::error::Error>> {
    const CHILD: &str = "PORTAL_TEST_DRY_ROLE";
    if let Ok(role) = std::env::var(CHILD) {
        let expected = if std::env::var_os("PORTAL_TEST_DRY_BAD").is_some() {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        };
        assert_eq!(command(&[role.into()]), expected);
        return Ok(());
    }
    assert_eq!(command(&[]), ExitCode::from(2));
    assert_eq!(
        command(&["serve".into(), "extra".into()]),
        ExitCode::from(2)
    );
    for (role, bad, expected) in [
        ("serve", false, ""),
        ("worker", false, ""),
        ("migrate", false, ""),
        ("serve", true, "OTERYN_NATIVE_TLS_KEY_FILE"),
        ("worker", true, "OTERYN_SMTP_PORT"),
        ("gateway", true, "GATEWAY_RELEASE_PORT"),
    ] {
        let mut child = std::process::Command::new(std::env::current_exe()?);
        child
            .env_clear()
            .args([
                "--exact",
                "check_config::dry_roles_collect_only_setting_names",
                "--nocapture",
            ])
            .env(CHILD, role)
            .env("OTERYN_DATABASE_URL", "postgres://127.0.0.1:1/unused");
        if bad {
            child.env("PORTAL_TEST_DRY_BAD", "1");
            for key in [
                "OTERYN_NATIVE_TLS_KEY_FILE",
                "OTERYN_SMTP_PORT",
                "GATEWAY_RELEASE_PORT",
                "OTERYN_ADMIN_PANEL",
                "GATEWAY_NATIVE_LOGIN_ENABLED",
            ] {
                child.env(key, "unexpected-input-marker");
            }
        }
        let output = child.output()?;
        assert!(output.status.success(), "{role} {bad}");
        let errors = String::from_utf8(output.stderr)?;
        assert!(errors.contains(expected));
        assert!(!errors.contains("unexpected-input-marker"));
        if bad && role == "serve" {
            assert!(errors.contains("OTERYN_ADMIN_PANEL"));
        }
    }
    Ok(())
}
