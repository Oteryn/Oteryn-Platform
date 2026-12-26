//! Read-only account security assessment (plan §5.5, T53).
//!
//! No wizard route exists in the Laravel reference or the published contracts.
//! Assessment composes authoritative, current identity facts; missing evidence never earns credit. Password age is informative,
//! not a reason to demand periodic password changes. This is not an authorization grant.

use std::{future::Future, pin::Pin, sync::Arc};

use axum::{
    Extension, Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use fluent_bundle::{FluentBundle, FluentResource};
use sqlx::{PgPool, types::time::OffsetDateTime};

use crate::{AccountId, accounts::Accounts};

/// Installed by the browser-session adapter, never from client input.
#[derive(Clone, Copy, Debug)]
pub struct Viewer(pub AccountId);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Evidence {
    Complete,
    Missing,
    #[default]
    Unknown,
}

/// Only non-secret facts cross this seam. A used/revoked key or an unconfirmed
/// backup address is Missing, not Complete. A pending TOTP enrollment is Missing.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    pub mfa: Evidence,
    pub recovery_key: Evidence,
    pub backup_email: Evidence,
    pub password_changed_at: Option<OffsetDateTime>,
}

pub type FactsFuture<'a> = Pin<Box<dyn Future<Output = Result<Facts, sqlx::Error>> + Send + 'a>>;

/// Implement with the public APIs of the owning identity modules when available.
pub trait FactsSource: Send + Sync {
    fn load(&self, account: AccountId) -> FactsFuture<'_>;
}

/// Explicit fallback until the dependency tasks supply authoritative APIs.
#[derive(Debug)]
pub struct UnavailableFacts;
impl FactsSource for UnavailableFacts {
    fn load(&self, _: AccountId) -> FactsFuture<'_> {
        Box::pin(async { Ok(Facts::default()) })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assessment {
    /// Email, MFA, recovery key, confirmed backup email, in that order.
    pub steps: [Evidence; 4],
    /// Number of positively verified protections; never a permission decision.
    pub completed: usize,
    pub password_changed_at: Option<OffsetDateTime>,
}

pub fn assess(
    email_verified_at: Option<OffsetDateTime>,
    facts: Facts,
    now: OffsetDateTime,
) -> Result<Assessment, StatusCode> {
    if email_verified_at.is_some_and(|date| date > now)
        || facts.password_changed_at.is_some_and(|date| date > now)
    {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let steps = [
        if email_verified_at.is_some() {
            Evidence::Complete
        } else {
            Evidence::Missing
        },
        facts.mfa,
        facts.recovery_key,
        facts.backup_email,
    ];
    Ok(Assessment {
        completed: steps.iter().filter(|s| **s == Evidence::Complete).count(),
        steps,
        password_changed_at: facts.password_changed_at,
    })
}

#[derive(Clone)]
pub struct Wizard {
    pub pool: PgPool,
    pub enabled: bool,
    pub facts: Arc<dyn FactsSource>,
}

impl std::fmt::Debug for Wizard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wizard")
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

/// Off unless the exact configuration value is true. Never infers dependency facts
/// from account updated_at, password hashes, pending enrollments or address presence.
pub fn configured(pool: PgPool) -> Router {
    production(
        pool,
        std::env::var("OTERYN_SECURITY_WIZARD_ENABLED").is_ok_and(|v| v == "true"),
    )
}
fn production(pool: PgPool, enabled: bool) -> Router {
    router(Wizard {
        pool: pool.clone(),
        enabled,
        facts: Arc::new(RecoveryFacts(pool)),
    })
}

/// Compose non-secret facts from their authoritative identity owners.
#[derive(Debug)]
struct RecoveryFacts(PgPool);
impl FactsSource for RecoveryFacts {
    fn load(&self, account: AccountId) -> FactsFuture<'_> {
        Box::pin(async move {
            let active: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM account_recovery_keys WHERE account_id=$1 AND confirmed_at IS NOT NULL AND revoked_at IS NULL AND used_at IS NULL)")
                .bind(account).fetch_one(&self.0).await?;
            let mfa = crate::mfa::confirmed(&self.0, account).await?;
            let backup = crate::email_change::confirmed_backup(&self.0, account).await?;
            let password_changed_at = sqlx::query_scalar("SELECT max(created_at) FROM credential_security_events WHERE account_id=$1 AND kind='password_changed'").bind(account).fetch_one(&self.0).await?;
            Ok(Facts {
                mfa: if mfa {
                    Evidence::Complete
                } else {
                    Evidence::Missing
                },
                backup_email: if backup {
                    Evidence::Complete
                } else {
                    Evidence::Missing
                },
                password_changed_at,
                recovery_key: if active {
                    Evidence::Complete
                } else {
                    Evidence::Missing
                },
            })
        })
    }
}

pub fn router(wizard: Wizard) -> Router {
    router_with_credentials(wizard, crate::navigation::sudo_enabled())
}

fn router_with_credentials(wizard: Wizard, credentials_enabled: bool) -> Router {
    Router::new()
        .route("/{lang}/account/security/wizard", get(page))
        .with_state((wizard, credentials_enabled))
}

async fn page(
    State((wizard, credentials_enabled)): State<(Wizard, bool)>,
    Path(lang): Path<String>,
    viewer: Option<Extension<Viewer>>,
    flags: Option<Extension<crate::recovery_key::FeatureFlags>>,
    chrome: Option<Extension<oteryn_ui::Chrome>>,
) -> Response {
    let response = async {
        if !wizard.enabled {
            return StatusCode::NOT_FOUND.into_response();
        }
        if lang != "pl" && lang != "en" {
            return StatusCode::NOT_FOUND.into_response();
        }
        let Some(Extension(Viewer(id))) = viewer else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        let account = match (Accounts { pool: wizard.pool }).find_by_id(id).await {
            Ok(Some(account))
                if matches!(account.status.as_str(), "active" | "pending_verification") =>
            {
                account
            }
            Ok(_) => return StatusCode::FORBIDDEN.into_response(),
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
        let facts = match wizard.facts.load(id).await {
            Ok(facts) => facts,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
        match assess(account.email_verified_at, facts, OffsetDateTime::now_utc()) {
            Ok(assessment) => match render(
                &lang,
                &assessment,
                chrome.map(|value| value.0),
                crate::recovery_key::Enabled::for_browser(flags.as_ref().map(|flags| &flags.0)).0,
                credentials_enabled,
            ) {
                Ok(html) => Html(html).into_response(),
                Err(status) => status.into_response(),
            },
            Err(status) => status.into_response(),
        }
    }
    .await;
    let mut response = response;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        axum::http::HeaderValue::from_static(
            "default-src 'none'; style-src 'self'; base-uri 'none'; frame-ancestors 'none'",
        ),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        axum::http::HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        axum::http::HeaderValue::from_static("no-referrer"),
    );
    response
}

pub fn settings_links(
    lang: &str,
    eligibility: &Option<(String, bool, bool)>,
    delivery: impl FnOnce() -> bool,
) -> Vec<(String, String)> {
    let mut links = Vec::new();
    let mut add = |path: &str, key: &str| {
        links.push((format!("/{lang}/{path}"), oteryn_ui::text(lang, key)));
    };
    if std::env::var("OTERYN_SECURITY_WIZARD_ENABLED").as_deref() == Ok("true") {
        add("account/security/wizard", "shell-account-wizard");
    }
    if let Some((status, verified, _)) = eligibility {
        if !verified && delivery() {
            add("verify-email/resend", "verify-resend");
        }
        if status == "active" && *verified && crate::recovery_key::Enabled::for_browser(None).0 {
            add("account/recovery-key", "shell-account-recovery-key");
        }
    }
    links
}

fn render(
    lang: &str,
    assessment: &Assessment,
    chrome: Option<oteryn_ui::Chrome>,
    recovery_key_available: bool,
    credentials_enabled: bool,
) -> Result<String, StatusCode> {
    let source = match lang {
        "pl" => include_str!("security_wizard_pl.ftl"),
        "en" => include_str!("security_wizard_en.ftl"),
        _ => return Err(StatusCode::NOT_FOUND),
    };
    let locale = lang
        .parse()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut bundle = FluentBundle::new(vec![locale]);
    let resource = FluentResource::try_new(source.to_owned())
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    bundle
        .add_resource(resource)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let text = |id: &str| -> Result<String, StatusCode> {
        let pattern = bundle
            .get_message(id)
            .and_then(|m| m.value())
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
        let mut errors = Vec::new();
        let value = bundle.format_pattern(pattern, None, &mut errors);
        if !errors.is_empty() {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        Ok(escape(&value))
    };
    let title = text("title")?;
    let mut html = format!(
        "<section class=\"op-card op-stack\" data-theme=\"dark\"><h1>{title}</h1><p>{}: {}/4</p><p>{}</p><ul>",
        text("score")?,
        assessment.completed,
        text("explanation")?
    );
    let mounted = |section: &str| {
        chrome
            .as_ref()
            .filter(|c| c.signed_in())
            .and_then(|c| c.entries.iter().find(|link| link.section == section))
    };
    for (id, state) in ["email", "mfa", "key", "backup"]
        .into_iter()
        .zip(assessment.steps)
    {
        let status = match state {
            Evidence::Complete => "complete",
            Evidence::Missing => "missing",
            Evidence::Unknown => "unknown",
        };
        let path = match id {
            "email"
                if state == Evidence::Missing
                    && chrome.as_ref().is_some_and(|c| c.registration_mounted) =>
            {
                Some("verify-email/resend")
            }
            "mfa" if mounted("account-mfa").is_some() => Some("mfa"),
            "backup" if mounted("account-email-change").is_some() => Some("account/security/email"),
            "key" if recovery_key_available => Some("account/recovery-key"),
            _ => None,
        };
        let mut label = text(id)?;
        if let Some(path) = path {
            label = format!("<a href=\"/{lang}/{path}\">{label}</a>");
        }
        html.push_str(&format!("<li>{label}: {}</li>", text(status)?));
    }
    for section in ["account-passkeys", "account-devices"] {
        if let Some(link) = mounted(section) {
            html.push_str(&format!(
                "<li><a href=\"{}\">{}</a></li>",
                escape(&link.url),
                escape(&link.label)
            ));
        }
    }
    let date = assessment
        .password_changed_at
        .map(|date| date.date().to_string())
        .unwrap_or(text("unknown")?);
    html.push_str(&format!(
        "</ul><p>{}: {date}</p><p>{}</p>",
        text("password")?,
        text("password-help")?
    ));
    if credentials_enabled {
        html.push_str(&format!(
            "<p><a href=\"/{lang}/account/security\">{}</a></p>",
            text("manage")?
        ));
    }
    html.push_str("</section>");
    use askama::Template;
    WizardPage {
        chrome: chrome.unwrap_or_else(|| {
            oteryn_ui::Registry::default().chrome(
                lang,
                &format!("/{lang}/account/security/wizard"),
                oteryn_ui::Account::Anonymous,
            )
        }),
        title,
        content: html,
    }
    .render()
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[derive(askama::Template)]
#[template(
    config = "../ui/askama.toml",
    source = "{% extends \"layout.html\" %}{% block title %}{{ title }}{% endblock %}{% block status_notices %}{% endblock %}{% block content %}{{ content|safe }}{% endblock %}",
    ext = "html"
)]
struct WizardPage {
    chrome: oteryn_ui::Chrome,
    title: String,
    content: String,
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
#[path = "security_wizard_tests.rs"]
mod tests;
