//! Optional verification for the portal's browser credential forms.
use axum::{
    body::{Body, to_bytes},
    extract::{OriginalUri, Request},
    http::{HeaderMap, Uri, header, uri::Authority},
};
use http_body_util::Full;
use serde::Deserialize;
use std::{fmt, net::IpAddr, sync::Arc, time::Duration};
use url::{Host, Url};

const DEFAULT_ENDPOINT: &str = "https://challenges.cloudflare.com/turnstile/v0/siteverify";
const ENABLED: &str = "OTERYN_TURNSTILE_ENABLED";
const SITE_KEY: &str = "OTERYN_TURNSTILE_SITE_KEY";
const SECRET_KEY: &str = "OTERYN_TURNSTILE_SECRET_KEY";
const VERIFY_URL: &str = "OTERYN_TURNSTILE_VERIFY_URL";
const TESTING_HOSTNAME: &str = "example.com";
const TESTING_SECRETS: [&str; 3] = [
    "1x0000000000000000000000000000000AA",
    "2x0000000000000000000000000000000AA",
    "3x0000000000000000000000000000000AA",
];

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("missing environment variable {0} (required when Turnstile is enabled)")]
    Missing(&'static str),
    #[error("invalid environment variable {0}")]
    Invalid(&'static str),
    #[error("OTERYN_TURNSTILE_SECRET_KEY uses a Cloudflare testing secret in production")]
    TestingSecretInProduction,
}

struct SecretKey(String);

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

#[derive(Clone)]
pub struct Verifier(Arc<Settings>);

impl fmt::Debug for Verifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TurnstileVerifier").finish_non_exhaustive()
    }
}

struct Settings {
    site_key: String,
    secret: SecretKey,
    testing_secret: bool,
    endpoint: Url,
    hosts: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    Invalid,
    Unavailable,
}

#[derive(Deserialize)]
struct Submission {
    #[serde(rename = "cf-turnstile-response")]
    token: String,
}

#[derive(Deserialize)]
struct Verification {
    success: bool,
    hostname: Option<String>,
    #[serde(default, rename = "error-codes")]
    errors: Vec<String>,
}

impl Verifier {
    pub fn from_env() -> Result<Option<Self>, ConfigError> {
        if matches!(
            std::env::var(ENABLED),
            Err(std::env::VarError::NotUnicode(_))
        ) {
            return Err(ConfigError::Invalid(ENABLED));
        }
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    pub fn from_lookup(
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, ConfigError> {
        let secret = lookup(SECRET_KEY);
        let testing_secret = secret
            .as_deref()
            .is_some_and(|key| TESTING_SECRETS.contains(&key));
        if testing_secret && lookup("OTERYN_ENV").as_deref() == Some("production") {
            return Err(ConfigError::TestingSecretInProduction);
        }
        match lookup(ENABLED).as_deref() {
            None | Some("false") => return Ok(None),
            Some("true") => {}
            _ => return Err(ConfigError::Invalid(ENABLED)),
        }
        let required = |key| {
            lookup(key)
                .filter(|value| !value.trim().is_empty())
                .ok_or(ConfigError::Missing(key))
        };
        let site_key = required(SITE_KEY)?;
        let secret = SecretKey(
            secret
                .filter(|value| !value.trim().is_empty())
                .ok_or(ConfigError::Missing(SECRET_KEY))?,
        );
        let endpoint = lookup(VERIFY_URL).unwrap_or_else(|| DEFAULT_ENDPOINT.to_owned());
        let endpoint = Url::parse(&endpoint).map_err(|_| ConfigError::Invalid(VERIFY_URL))?;
        let loopback = match endpoint.host() {
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            Some(Host::Domain("localhost")) => true,
            _ => false,
        };
        if !(endpoint.scheme() == "https" || (endpoint.scheme() == "http" && loopback))
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(ConfigError::Invalid(VERIFY_URL));
        }
        let public =
            lookup("OTERYN_PUBLIC_ORIGIN").unwrap_or_else(|| "http://localhost:3000".to_owned());
        let origin =
            Url::parse(&public).map_err(|_| ConfigError::Invalid("OTERYN_PUBLIC_ORIGIN"))?;
        let host = origin
            .host_str()
            .ok_or(ConfigError::Invalid("OTERYN_PUBLIC_ORIGIN"))?;
        let mut hosts = vec![host.to_owned()];
        if lookup("OTERYN_ADMIN_PANEL").as_deref() == Some("true")
            && let Some(admin) = lookup("OTERYN_ADMIN_HOST")
        {
            let authority: Authority = admin
                .parse()
                .map_err(|_| ConfigError::Invalid("OTERYN_ADMIN_HOST"))?;
            hosts.push(authority.host().to_owned());
        }
        Ok(Some(Self(Arc::new(Settings {
            site_key,
            secret,
            testing_secret,
            endpoint,
            hosts,
        }))))
    }

    /// Verify a form after CSRF. Restore the exact form body for existing consumers.
    pub async fn verify_submission(
        &self,
        request: &mut Request,
        source: IpAddr,
    ) -> Result<(), Rejection> {
        let body = std::mem::replace(request.body_mut(), Body::empty());
        let bytes = to_bytes(body, 16 * 1024)
            .await
            .map_err(|_| Rejection::Invalid)?;
        *request.body_mut() = Body::from(bytes.clone());
        let Submission { token } =
            serde_urlencoded::from_bytes(&bytes).map_err(|_| Rejection::Invalid)?;
        if token.trim().is_empty() || token.len() > 2048 {
            return Err(Rejection::Invalid);
        }
        let uri = request
            .extensions()
            .get::<OriginalUri>()
            .map_or(request.uri(), |original| &original.0);
        let host = request_host(request.headers(), uri).ok_or(Rejection::Invalid)?;
        if !self
            .0
            .hosts
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&host))
        {
            return Err(Rejection::Invalid);
        }
        let verification =
            tokio::time::timeout(Duration::from_secs(3), self.exchange(&token, source))
                .await
                .map_err(|_| Rejection::Unavailable)??;
        if verification.success {
            let verified = verification
                .hostname
                .filter(|hostname| !hostname.is_empty())
                .ok_or(Rejection::Unavailable)?;
            let expected = if self.0.testing_secret {
                TESTING_HOSTNAME
            } else {
                &host
            };
            if verified.eq_ignore_ascii_case(expected) {
                return Ok(());
            }
        } else if verification
            .errors
            .iter()
            .any(|code| code == "internal-error")
        {
            return Err(Rejection::Unavailable);
        }
        Err(Rejection::Invalid)
    }

    async fn exchange(&self, response: &str, source: IpAddr) -> Result<Verification, Rejection> {
        use Rejection::Unavailable;
        let endpoint = &self.0.endpoint;
        let remoteip = source.to_string();
        let body = serde_urlencoded::to_string([
            ("secret", self.0.secret.0.as_str()),
            ("response", response),
            ("remoteip", remoteip.as_str()),
        ])
        .map_err(|_| Unavailable)?;
        let request = hyper::Request::post(endpoint.path())
            .header(
                header::HOST,
                &endpoint[url::Position::BeforeHost..url::Position::AfterPort],
            )
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::ACCEPT, "application/json")
            .header(header::ACCEPT_ENCODING, "identity")
            .body(Full::new(body.into()))
            .map_err(|_| Unavailable)?;
        let response = crate::http_client::exchange(endpoint, request, 4096)
            .await
            .map_err(|_| Unavailable)?;
        serde_json::from_slice(&response).map_err(|_| Unavailable)
    }
}

fn request_host(headers: &HeaderMap, uri: &Uri) -> Option<String> {
    let mut hosts = headers.get_all(header::HOST).iter();
    let host = match hosts.next() {
        Some(value) => {
            let host: Authority = value.to_str().ok()?.parse().ok()?;
            if hosts.next().is_some()
                || uri.authority().is_some_and(|authority| {
                    !authority.as_str().eq_ignore_ascii_case(host.as_str())
                })
            {
                return None;
            }
            host
        }
        None => uri.authority()?.clone(),
    };
    Some(host.host().to_owned())
}

/// Only public presentation data is passed into templates.
#[derive(Debug, Default)]
pub struct Widget {
    pub site_key: String,
    pub nonce: String,
    pub error: String,
}

impl Widget {
    pub fn new(config: Option<&Verifier>, nonce: Option<&str>, rejected: bool, lang: &str) -> Self {
        let Some(config) = config else {
            return Self::default();
        };
        Self {
            site_key: config.0.site_key.clone(),
            nonce: nonce.unwrap_or_default().to_owned(),
            error: if rejected {
                super::http::text(lang, "turnstile-invalid")
            } else {
                String::new()
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::post};

    #[derive(Deserialize)]
    struct SiteverifyForm {
        response: String,
    }

    #[tokio::test]
    async fn siteverify_hostname_depends_on_the_configured_secret()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/verify", listener.local_addr()?);
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/verify",
                    post(|axum::Form(form): axum::Form<SiteverifyForm>| async move {
                        Json(serde_json::json!({"success": true, "hostname": form.response}))
                    }),
                ),
            )
            .await
        });

        for (secret, hostname, expected) in [
            ("real-secret-fixture", "localhost", Ok(())),
            (
                "real-secret-fixture",
                TESTING_HOSTNAME,
                Err(Rejection::Invalid),
            ),
            (
                "1x0000000000000000000000000000000AB",
                TESTING_HOSTNAME,
                Err(Rejection::Invalid),
            ),
        ]
        .into_iter()
        .chain(TESTING_SECRETS.into_iter().flat_map(|secret| {
            [
                (secret, TESTING_HOSTNAME, Ok(())),
                (secret, "localhost", Err(Rejection::Invalid)),
                (secret, "other.example.test", Err(Rejection::Invalid)),
            ]
        })) {
            let verifier = Verifier::from_lookup(|name| match name {
                ENABLED => Some("true".into()),
                SITE_KEY => Some("test-site-key".into()),
                SECRET_KEY => Some(secret.into()),
                VERIFY_URL => Some(endpoint.clone()),
                "OTERYN_ENV" => Some("testing".into()),
                _ => None,
            })?
            .ok_or("Turnstile must be enabled")?;
            let mut request = Request::builder()
                .header(header::HOST, "localhost")
                .body(Body::from(format!("cf-turnstile-response={hostname}")))?;
            assert_eq!(
                verifier
                    .verify_submission(&mut request, IpAddr::from([127, 0, 0, 1]))
                    .await,
                expected,
                "Siteverify hostname {hostname}",
            );
        }
        server.abort();
        Ok(())
    }

    #[test]
    fn production_rejects_each_testing_secret_even_when_disabled() {
        for secret in TESTING_SECRETS {
            for enabled in ["true", "false"] {
                assert!(matches!(
                    Verifier::from_lookup(|name| match name {
                        ENABLED => Some(enabled.into()),
                        SITE_KEY => Some("test-site-key".into()),
                        SECRET_KEY => Some(secret.into()),
                        "OTERYN_ENV" => Some("production".into()),
                        _ => None,
                    }),
                    Err(ConfigError::TestingSecretInProduction)
                ));
            }
        }
    }
}
