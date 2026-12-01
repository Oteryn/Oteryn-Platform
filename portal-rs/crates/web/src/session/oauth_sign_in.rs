//! Session-bound continuations for validated OAuth browser requests.
use super::{BrowserSession, hash, random_token, valid_id};
use axum::{
    http::{HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use oteryn_identity::login::authorize_return;

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Attempt(Option<String>);

impl std::fmt::Debug for Attempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Attempt").finish_non_exhaustive()
    }
}

impl Attempt {
    pub fn from_uri(uri: &Uri) -> Result<Self, StatusCode> {
        let fields: Vec<(String, String)> = serde_urlencoded::from_str(uri.query().unwrap_or(""))
            .map_err(|_| StatusCode::BAD_REQUEST)?;
        let mut ids = fields
            .into_iter()
            .filter_map(|(key, value)| (key == "oauth_attempt").then_some(value));
        let id = ids.next();
        if id.as_deref().is_some_and(|id| !valid_id(id)) || ids.next().is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(Self(id))
    }

    pub fn is_present(&self) -> bool {
        self.0.is_some()
    }

    pub fn suffix(&self) -> String {
        self.0
            .as_ref()
            .map(|id| format!("?oauth_attempt={id}"))
            .unwrap_or_default()
    }

    /// An explicit attempt must belong to this anonymous session before it
    /// can allocate a separate authentication ceremony.
    pub async fn available(&self, session: &BrowserSession) -> Result<bool, sqlx::Error> {
        let Some(id) = &self.0 else {
            return Ok(true);
        };
        let inner = session.inner.lock().await;
        let Some(record) = inner
            .record
            .as_ref()
            .filter(|record| record.account_id.is_none())
        else {
            return Ok(false);
        };
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM web_sessions
             WHERE id_hash=$1 AND account_id IS NULL
                AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()
                AND (data->'oauth_sign_in'->($2::text)->>'expires')::bigint
                    > extract(epoch FROM clock_timestamp()))",
        )
        .bind(hash(&record.id))
        .bind(id)
        .fetch_one(&session.pool)
        .await
    }

    /// Consume only the selected entry under the live, authenticated session.
    pub async fn take(&self, session: &BrowserSession) -> Result<Option<String>, sqlx::Error> {
        let Some(id) = &self.0 else {
            return Ok(None);
        };
        let inner = session.inner.lock().await;
        let Some(record) = inner
            .record
            .as_ref()
            .filter(|record| record.account_id.is_some())
        else {
            return Ok(None);
        };
        let target: Option<String> = sqlx::query_scalar(
            "WITH locked AS MATERIALIZED (
                SELECT data->'oauth_sign_in'->($2::text) AS attempt
                FROM web_sessions WHERE id_hash=$1 FOR UPDATE
             )
             UPDATE web_sessions SET
                 data=jsonb_set(data,'{oauth_sign_in}',(data->'oauth_sign_in')-($2::text))
             FROM locked WHERE id_hash=$1 AND attempt IS NOT NULL
                 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()
                 AND (attempt->>'expires')::bigint > extract(epoch FROM clock_timestamp())
             RETURNING attempt->>'target'",
        )
        .bind(hash(&record.id))
        .bind(id)
        .fetch_optional(&session.pool)
        .await?;
        Ok(target.filter(|target| {
            authorize_return(target)
                && oteryn_gameauth::oauth::Config::from_env().enabled
                && (!target.starts_with("/oauth/challenge?")
                    || oteryn_gameauth::oauth::challenge::ChallengeConfig::from_env().enabled)
        }))
    }
}

/// Reached only for a validated signed-out OAuth GET. Limit storage per
/// session and refuse new attempts at capacity without displacing live ones.
pub(crate) async fn redirect(
    session: &BrowserSession,
    target: &str,
    mut response: Response,
) -> Response {
    if !authorize_return(target) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let result = async {
        let id = random_token()?;
        let inner = session.inner.lock().await;
        let record = inner.record.as_ref().ok_or(sqlx::Error::RowNotFound)?;
        let changed = sqlx::query(
            "WITH locked AS MATERIALIZED (
                SELECT data->'oauth_sign_in' AS attempts FROM web_sessions
                WHERE id_hash=$1 AND account_id IS NULL FOR UPDATE
             ), live AS (
                SELECT COALESCE(jsonb_object_agg(key,value),'{}'::jsonb) AS attempts
                FROM locked, LATERAL jsonb_each(locked.attempts)
                WHERE (value->>'expires')::bigint > extract(epoch FROM clock_timestamp())
             )
             UPDATE web_sessions SET data=jsonb_set(data,'{oauth_sign_in}',live.attempts ||
                jsonb_build_object($2::text,jsonb_build_object(
                    'target',$3::text,'expires',extract(epoch FROM clock_timestamp())::bigint+900)))
             FROM locked,live WHERE id_hash=$1
                 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()
                 AND (SELECT count(*) FROM jsonb_object_keys(live.attempts)) < 16",
        )
        .bind(hash(&record.id))
        .bind(&id)
        .bind(target)
        .execute(&session.pool)
        .await?;
        Ok::<_, sqlx::Error>((id, changed.rows_affected() == 1))
    }
    .await;
    match result {
        Ok((id, true)) => {
            let Some(login) = response
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
            else {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            };
            let location = format!("{login}{}", Attempt(Some(id)).suffix());
            let Ok(location) = HeaderValue::from_str(&location) else {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            };
            response.headers_mut().insert(header::LOCATION, location);
            response
        }
        Ok((_, false)) => StatusCode::CONFLICT.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_attempt_query_is_unambiguous() -> Result<(), StatusCode> {
        let id = "a".repeat(64);
        let uri = |query: &str| {
            format!("/en/login?{query}")
                .parse::<Uri>()
                .map_err(|_| StatusCode::BAD_REQUEST)
        };
        assert!(!Attempt::from_uri(&uri("return=%2Fadmin")?)?.is_present());
        assert_eq!(
            Attempt::from_uri(&uri(&format!("oauth_attempt={id}"))?)?.suffix(),
            format!("?oauth_attempt={id}"),
        );
        for query in [
            "oauth_attempt=%2F%2Fevil.example".to_owned(),
            "oauth_attempt=".to_owned(),
            format!("oauth_attempt={id}&oauth%5Fattempt={id}"),
        ] {
            assert_eq!(
                Attempt::from_uri(&uri(&query)?),
                Err(StatusCode::BAD_REQUEST)
            );
        }
        Ok(())
    }
}
