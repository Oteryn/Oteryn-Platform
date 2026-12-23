use super::*;
use axum::{
    Extension, Router,
    body::to_bytes,
    extract::{ConnectInfo, Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use oteryn_internal_api::canonical::{self, Value};
use std::net::SocketAddr;

const BASE: &str = "/api/v1/game-auth/device-sessions";
fn failure(error: Failure) -> Response {
    let (status, message) = match error {
        // The accepted session contract supersedes the proposed 403/409 table.
        Failure::Forbidden | Failure::Conflict | Failure::Denied => {
            (StatusCode::UNAUTHORIZED, "device_authorization_unavailable")
        }
        Failure::Unavailable | Failure::Retryable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "device_authorization_unavailable",
        ),
        Failure::Invalid => (StatusCode::BAD_REQUEST, "invalid_request"),
        Failure::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "invalid_request"),
        Failure::Throttled => (StatusCode::TOO_MANY_REQUESTS, "too_many_requests"),
    };
    let mut response = (
        status,
        axum::Json(wire::ErrorResponse {
            error: message.into(),
        }),
    )
        .into_response();
    if error == Failure::Throttled {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, header::HeaderValue::from_static("60"));
    }
    response
}
async fn no_cache(request: Request, next: axum::middleware::Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store, private"),
    );
    response
        .headers_mut()
        .insert(header::PRAGMA, header::HeaderValue::from_static("no-cache"));
    response
}
/// No insecure-loopback exception is enabled by this adapter.
pub fn router<S: Clone + Send + Sync + 'static>(sessions: Sessions) -> Router<S> {
    Router::new()
        .route(BASE, post(handle))
        .route(&format!("{BASE}/native-characters"), post(handle))
        .route(&format!("{BASE}/tickets"), post(handle))
        .route(&format!("{BASE}/revoke"), post(handle))
        .route(
            &format!("{BASE}/{{*rest}}"),
            post(|| async { failure(Failure::Unavailable) }),
        )
        .with_state(sessions)
        .layer(axum::middleware::from_fn(no_cache))
}
/// Native device routes remain unavailable unless explicitly enabled.
pub fn routes<S: Clone + Send + Sync + 'static>(pool: PgPool) -> Router<S> {
    let settings = configured_settings(|key| {
        std::env::var_os(key).map(|value| value.into_string().unwrap_or_default())
    });
    // The application supplies its guarded authority through the same explicit
    // authority injection used by the OAuth ticket composition. Missing wiring denies.
    router(Sessions::new(
        pool,
        settings,
        Arc::new(UnavailableAuthority),
    ))
}
pub(super) fn configured_settings(get: impl Fn(&str) -> Option<String>) -> Settings {
    let defaults = Settings::default();
    Settings {
        enabled: get("OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED").as_deref() == Some("true")
            && oteryn_core::restricted_environment(&get),
        environment: get("APP_ENV").unwrap_or_default(),
        // A supplied invalid value fails the same bounds check as an explicit zero.
        absolute_seconds: get("OTERYN_NATIVE_REMEMBERED_DEVICES_ABSOLUTE_SECONDS")
            .map_or(defaults.absolute_seconds, |value| {
                value.parse().unwrap_or_default()
            }),
        idle_seconds: get("OTERYN_NATIVE_REMEMBERED_DEVICES_IDLE_SECONDS")
            .map_or(defaults.idle_seconds, |value| {
                value.parse().unwrap_or_default()
            }),
        requests_per_minute: get("OTERYN_NATIVE_REMEMBERED_DEVICES_REQUESTS_PER_MINUTE")
            .map_or(defaults.requests_per_minute, |value| {
                value.parse().unwrap_or_default()
            }),
    }
}
#[cfg(test)]
mod configuration_tests {
    use super::*;
    #[test]
    fn invalid_device_bounds_refuse_configuration() {
        for (name, value) in [
            (
                "OTERYN_NATIVE_REMEMBERED_DEVICES_ABSOLUTE_SECONDS",
                "2592001",
            ),
            ("OTERYN_NATIVE_REMEMBERED_DEVICES_IDLE_SECONDS", "0"),
            ("OTERYN_NATIVE_REMEMBERED_DEVICES_REQUESTS_PER_MINUTE", "61"),
            (
                "OTERYN_NATIVE_REMEMBERED_DEVICES_REQUESTS_PER_MINUTE",
                "bad",
            ),
        ] {
            let settings = configured_settings(|key| {
                match key {
                    "OTERYN_ENV" | "APP_ENV" => Some("testing"),
                    "OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED" => Some("true"),
                    key if key == name => Some(value),
                    _ => None,
                }
                .map(str::to_owned)
            });
            assert!(settings.check().is_err(), "{name}");
        }
    }

    #[test]
    fn canonical_production_vetoes_device_enrollment() {
        for canonical in ["production", "testing", "preprod"] {
            let settings = configured_settings(|key| {
                Some(
                    match key {
                        "OTERYN_ENV" => canonical,
                        "APP_ENV" => "testing",
                        "OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED" => "true",
                        _ => return None,
                    }
                    .into(),
                )
            });
            assert_eq!(settings.check().is_ok(), canonical != "production");
        }
    }
}
async fn handle(
    State(mut sessions): State<Sessions>,
    authority: Option<Extension<Arc<dyn NativeAuthority>>>,
    request: Request,
) -> Response {
    if let Some(Extension(authority)) = authority {
        sessions.authority = authority;
    }
    let surface = surface(request.uri().path());
    match dispatch(sessions, request).await {
        Ok(value) => axum::Json(value).into_response(),
        Err(error) => {
            crate::refusal_log::warn(surface, reason(error), None);
            failure(error)
        }
    }
}
fn surface(path: &str) -> &'static str {
    match path.strip_prefix(BASE) {
        Some("/tickets") => "device_ticket",
        Some("/native-characters") => "device_characters",
        Some("/revoke") => "device_revoke",
        _ => "device_enroll",
    }
}
/// Log codes. Several of these share one wire answer.
fn reason(error: Failure) -> &'static str {
    match error {
        Failure::Denied => "device_denied",
        Failure::Forbidden => "device_forbidden",
        Failure::Conflict => "device_conflict",
        Failure::Unavailable => "device_unavailable",
        Failure::Retryable => "device_retry_exhausted",
        Failure::Invalid => "device_request_invalid",
        Failure::TooLarge => "device_request_too_large",
        Failure::Throttled => "device_throttled",
    }
}

async fn dispatch(sessions: Sessions, request: Request) -> Result<wire::DeviceResponse> {
    sessions.settings.check()?;
    if request.extensions().get::<VerifiedHttps>().is_none() {
        return Err(Failure::Unavailable);
    }
    // Use the socket source only. Missing peer information denies rather than
    // accepting caller-supplied forwarding headers or a credential-keyed limit.
    let source = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .ok_or(Failure::Unavailable)?
        .0
        .ip();
    let source = source_prefix(source);
    throttle(&sessions, &source).await?;
    let enroll = request.uri().path() == BASE;
    let path = request.uri().path().to_string();
    let (parts, body) = request.into_parts();
    let headers = &parts.headers;
    let length = if let Some(value) = headers.get(header::CONTENT_LENGTH) {
        let raw = value.to_str().map_err(|_| Failure::Invalid)?;
        if raw.is_empty()
            || !raw.bytes().all(|b| b.is_ascii_digit())
            || (raw.len() > 1 && raw.starts_with('0'))
        {
            return Err(Failure::Invalid);
        }
        let n = raw.parse::<usize>().map_err(|_| Failure::TooLarge)?;
        if n > 1024 {
            return Err(Failure::TooLarge);
        }
        Some(n)
    } else {
        None
    };
    if headers.get_all(header::CONTENT_LENGTH).iter().count() > 1
        || headers.get_all(header::CONTENT_TYPE).iter().count() != 1
        || !headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json"))
            })
        || headers.contains_key(header::TRANSFER_ENCODING)
        || headers.get_all(header::CONTENT_ENCODING).iter().count() > 1
        || headers
            .get(header::CONTENT_ENCODING)
            .is_some_and(|v| v != "identity")
    {
        return Err(Failure::Invalid);
    }
    let body = to_bytes(body, 1024).await.map_err(|_| Failure::TooLarge)?;
    if length.is_some_and(|n| n != body.len()) {
        return Err(Failure::Invalid);
    }
    if headers.get_all(header::AUTHORIZATION).iter().count() != 1 {
        return Err(Failure::Denied);
    }
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .filter(|s| s.len() <= 8192)
        .ok_or(Failure::Denied)?;
    let secret = if enroll {
        // OAuth tokens in the new portal are opaque. Verification belongs solely
        // to the owning OAuth implementation, not a second JWT authenticator.
        authorization
            .strip_prefix("Bearer ")
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic()))
            .ok_or(Failure::Denied)?
    } else {
        authorization
            .strip_prefix("OterynDevice ")
            .filter(|s| valid_secret(s))
            .ok_or(Failure::Denied)?
    };
    if enroll {
        let (remembered, key) = decode_enrollment(&body, parts.uri.query().is_some())?;
        return sessions
            .enroll_class(secret, remembered, key)
            .await
            .map(|c| wire::DeviceResponse::Enrollment(c.payload()));
    }
    let operation = wire::decode_operation(&body, parts.uri.query().is_some())?;
    let client = operation.client_id;
    if path == format!("{BASE}/revoke") {
        sessions.revoke(secret, client).await?;
        return Ok(wire::DeviceResponse::Revoke(wire::RevokeResponse {
            protocol_version: 1,
            revoked: true,
        }));
    }
    let purpose = if path == format!("{BASE}/tickets") {
        Purpose::Ticket
    } else {
        Purpose::Characters
    };
    sessions.operate(secret, client, Some(purpose)).await
}
pub(super) async fn throttle(sessions: &Sessions, source: &str) -> Result<()> {
    sqlx::query("DELETE FROM device_session_source_limits WHERE source_hash IN (SELECT source_hash FROM device_session_source_limits WHERE window_start < floor(extract(epoch FROM clock_timestamp()))::bigint-$1 LIMIT 128 FOR UPDATE SKIP LOCKED) AND window_start < floor(extract(epoch FROM clock_timestamp()))::bigint-$1")
        .bind(60_i64).execute(&sessions.pool).await.map_err(unavailable)?;
    let attempts: i32 = sqlx::query_scalar("INSERT INTO device_session_source_limits(source_hash,window_start,attempts) VALUES($1,floor(extract(epoch FROM clock_timestamp()))::bigint,1) ON CONFLICT(source_hash) DO UPDATE SET window_start=CASE WHEN device_session_source_limits.window_start <= EXCLUDED.window_start-60 THEN EXCLUDED.window_start ELSE device_session_source_limits.window_start END, attempts=CASE WHEN device_session_source_limits.window_start <= EXCLUDED.window_start-60 THEN 1 ELSE least(device_session_source_limits.attempts+1,61) END RETURNING attempts")
        .bind(hash(source)).fetch_one(&sessions.pool).await.map_err(unavailable)?;
    if attempts > sessions.settings.requests_per_minute {
        Err(Failure::Throttled)
    } else {
        Ok(())
    }
}
// Exactly the original unbound remembered request or the four-member bound
// extension. The unbound form is remembered only; false requires a proof.
pub(super) fn decode_enrollment(body: &[u8], query: bool) -> Result<(bool, Option<DeviceKey>)> {
    if query {
        return Err(Failure::Invalid);
    }
    wire::reject_escapes(body)?;
    let value = canonical::decode(body, 1024, 2).map_err(|_| Failure::Invalid)?;
    let _: wire::EnrollmentRequest = serde_json::from_slice(body).map_err(|_| Failure::Invalid)?;
    let Value::Object(fields) = &value else {
        return Err(Failure::Invalid);
    };
    if value.get("protocol_version") != Some(&Value::Unsigned(1)) {
        return Err(Failure::Invalid);
    }
    let Some(Value::Bool(remembered)) = value.get("remember_device") else {
        return Err(Failure::Invalid);
    };
    match fields.len() {
        2 if *remembered => return Ok((true, None)),
        4 => {}
        _ => return Err(Failure::Invalid),
    }
    let decode_bytes = |name: &str, length: usize| -> Result<Vec<u8>> {
        let Some(Value::String(raw)) = value.get(name) else {
            return Err(Failure::Invalid);
        };
        let bytes = URL_SAFE_NO_PAD.decode(raw).map_err(|_| Failure::Invalid)?;
        if bytes.len() != length || URL_SAFE_NO_PAD.encode(&bytes) != *raw {
            return Err(Failure::Invalid);
        }
        Ok(bytes)
    };
    Ok((
        *remembered,
        Some(DeviceKey {
            public_key: decode_bytes("device_public_key", 32)?,
            signature: decode_bytes("enrollment_proof", 64)?,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refusals_have_stable_reason_and_surface_codes() {
        for (error, code) in [
            (Failure::Denied, "device_denied"),
            (Failure::Forbidden, "device_forbidden"),
            (Failure::Conflict, "device_conflict"),
            (Failure::Unavailable, "device_unavailable"),
            (Failure::Retryable, "device_retry_exhausted"),
            (Failure::Invalid, "device_request_invalid"),
            (Failure::TooLarge, "device_request_too_large"),
            (Failure::Throttled, "device_throttled"),
        ] {
            assert_eq!(reason(error), code);
        }
        for (suffix, name) in [
            ("", "device_enroll"),
            ("/tickets", "device_ticket"),
            ("/native-characters", "device_characters"),
            ("/revoke", "device_revoke"),
        ] {
            assert_eq!(surface(&format!("{BASE}{suffix}")), name);
        }
    }
    #[test]
    fn exact_requests() {
        let bound = include_bytes!(
            "../../../../docs/contracts/fixtures/remembered-device-v1/remembered-enroll.json"
        );
        assert!(matches!(
            decode_enrollment(bound, false),
            Ok((true, Some(_)))
        ));
        let unbound =
            include_bytes!("../../../../docs/contracts/fixtures/remembered-device-v1/enroll.json");
        assert!(matches!(
            decode_enrollment(unbound, false),
            Ok((true, None))
        ));
        for body in [&bound[..], &unbound[..]] {
            assert!(matches!(
                decode_enrollment(body, true),
                Err(Failure::Invalid)
            ));
        }
        for body in [
            r#"{"protocol_version":1,"remember_device":false}"#,
            r#"{"protocol_version":1,"remember_device":true,"device_public_key":"6kpsY-KcUgq-9VB7Ey7F-ZVHdq6-vnuSQh7qaRRG0iw"}"#,
            r#"{"protocol_version":1,"remember_device":true,"device_public_key":null,"enrollment_proof":null}"#,
            r#"{"protocol_version":"1","remember_device":true}"#,
            r#"{"protocol_version":1,"remember_device":"true"}"#,
            r#"{"protocol_version":2,"remember_device":true}"#,
            r#"{"protocol_version":1,"remember_device":true,"account_id":"x"}"#,
            r#"{"protocol_version":1,"account_id":"x"}"#,
            r#"{"protocol_version":1,"remember_device":true,"remember_device":true}"#,
            r#"{"protocol_version":1,"protocol_vers\u0069on":1}"#,
            r#"{"protocol_version":1}"#,
            r#"[]"#,
        ] {
            assert!(
                matches!(
                    decode_enrollment(body.as_bytes(), false),
                    Err(Failure::Invalid)
                ),
                "{body}"
            );
        }
    }
}

fn source_prefix(source: std::net::IpAddr) -> String {
    match source.to_canonical() {
        std::net::IpAddr::V4(ip) => ip.to_string(),
        std::net::IpAddr::V6(ip) => {
            let prefix = u128::from(ip) & (u128::MAX << 64);
            std::net::Ipv6Addr::from(prefix).to_string()
        }
    }
}

#[test]
fn source_prefix_groups_ipv6_and_preserves_ipv4()
-> std::result::Result<(), std::net::AddrParseError> {
    assert_eq!(
        source_prefix("2001:db8:1:2::1".parse()?),
        source_prefix("2001:db8:1:2::ffff".parse()?)
    );
    assert_ne!(
        source_prefix("2001:db8:1:2::1".parse()?),
        source_prefix("2001:db8:1:3::1".parse()?)
    );
    assert_eq!(source_prefix("192.0.2.1".parse()?), "192.0.2.1");
    let mapped = source_prefix("::ffff:192.0.2.1".parse()?);
    assert_eq!(mapped, "192.0.2.1");
    assert_ne!(mapped, source_prefix("::ffff:192.0.2.2".parse()?));
    Ok(())
}
