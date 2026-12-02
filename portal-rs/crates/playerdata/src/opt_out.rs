//! Owner journal opt-out. The account preference outlives the erasure job and
//! its retention tombstones.
use askama::Template;
use axum::{
    Extension, Form,
    extract::{FromRequest, Path, Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::{self, FromFnLayer, Next},
    response::{Html, IntoResponse, Redirect, Response},
};
use oteryn_web::session::BrowserSession;
use serde::Deserialize;
use sqlx::PgPool;
use std::{future::Future, pin::Pin};
use uuid::Uuid;

use super::{Error, Result, lock_account};

pub const ACTION: &str = "action=journal-opt-out";

type DispatchFuture = Pin<Box<dyn Future<Output = Response> + Send>>;
type Dispatch =
    fn(State<PgPool>, Extension<BrowserSession>, Path<String>, Request, Next) -> DispatchFuture;
type PrivacyLayer = FromFnLayer<
    Dispatch,
    PgPool,
    (
        State<PgPool>,
        Extension<BrowserSession>,
        Path<String>,
        Request,
    ),
>;

/// Add the journal action inside the existing privacy route's session and
/// CSRF middleware. The privacy router supplies the default-off flag.
pub fn privacy(pool: PgPool) -> PrivacyLayer {
    middleware::from_fn_with_state(pool, |pool, session, lang, request, next| {
        Box::pin(dispatch(pool, session, lang, request, next))
    })
}

async fn dispatch(
    State(pool): State<PgPool>,
    Extension(session): Extension<BrowserSession>,
    Path(lang): Path<String>,
    request: Request,
    next: Next,
) -> Response {
    let Some(query) = request
        .uri()
        .query()
        .filter(|query| query.split('&').any(|part| part == ACTION))
    else {
        return next.run(request).await;
    };
    if query != ACTION {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let mut response = match *request.method() {
        Method::GET => show(&pool, &session, &lang).await.into_response(),
        Method::POST => submit(&pool, &session, &lang, request)
            .await
            .into_response(),
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    };
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

#[derive(Template)]
#[template(
    ext = "html",
    source = r#"<!doctype html>
<html lang="{{ lang }}">
<head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>{{ title }}</title></head>
<body><main><h1>{{ title }}</h1><p>{{ description }}</p>
{% if !opted_out %}<form method="post" action="?action=journal-opt-out">
<input type="hidden" name="_csrf" value="{{ csrf }}">
<button type="submit">{{ title }}</button>
</form>{% endif %}
</main></body></html>"#
)]
struct Page<'a> {
    lang: &'a str,
    title: &'static str,
    description: &'static str,
    opted_out: bool,
    csrf: String,
}

async fn show(
    pool: &PgPool,
    session: &BrowserSession,
    lang: &str,
) -> std::result::Result<Html<String>, StatusCode> {
    check_lang(lang)?;
    let account = session.account_id().await.ok_or(StatusCode::FORBIDDEN)?;
    let opted_out: bool = sqlx::query_scalar(
        "SELECT journal_opted_out FROM accounts WHERE id=$1 AND status IN ('active','suspended')",
    )
    .bind(account)
    .fetch_optional(pool)
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    .ok_or(StatusCode::FORBIDDEN)?;
    let (title, description) = match (lang, opted_out) {
        ("pl", true) => (
            "Dziennik w portalu wyłączony",
            "Portal nie używa już danych dziennika z gry i zlecił ich usunięcie. Prywatne notatki tygodniowe i cele osobiste pozostają na Twoim koncie.",
        ),
        ("pl", false) => (
            "Wyłącz dziennik w portalu",
            "Portal przestanie używać danych dziennika z gry i zleci ich usunięcie. Prywatne notatki tygodniowe i cele osobiste pozostaną na Twoim koncie.",
        ),
        (_, true) => (
            "Journal disabled in the portal",
            "The portal has stopped using your Game journal data and scheduled its deletion. Your private weekly notes and personal goals stay in your account.",
        ),
        (_, false) => (
            "Disable journal in the portal",
            "The portal will stop using your Game journal data and schedule its deletion. Your private weekly notes and personal goals will stay in your account.",
        ),
    };
    Page {
        lang,
        title,
        description,
        opted_out,
        csrf: session
            .csrf_token()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
    }
    .render()
    .map(Html)
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OptOutForm {
    _csrf: Option<String>,
}

async fn submit(
    pool: &PgPool,
    session: &BrowserSession,
    lang: &str,
    request: Request,
) -> std::result::Result<Redirect, StatusCode> {
    check_lang(lang)?;
    let account = session.account_id().await.ok_or(StatusCode::FORBIDDEN)?;
    let Form(_) = Form::<OptOutForm>::from_request(request, &())
        .await
        .map_err(|error| error.status())?;
    let session_hash = session.identity_hash().await.ok_or(StatusCode::FORBIDDEN)?;
    apply(pool, account, &session_hash)
        .await
        .map_err(|error| match error {
            Error::Denied => StatusCode::FORBIDDEN,
            _ => StatusCode::SERVICE_UNAVAILABLE,
        })?;
    Ok(Redirect::to(&format!("/{lang}/account/privacy?{ACTION}")))
}

fn check_lang(lang: &str) -> std::result::Result<(), StatusCode> {
    match lang {
        "en" | "pl" => Ok(()),
        _ => Err(StatusCode::NOT_FOUND),
    }
}

async fn apply(pool: &PgPool, account: Uuid, session_hash: &[u8]) -> Result<()> {
    let mut tx = pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    let account_key = account.to_string();
    lock_account(&mut tx, &account_key).await?;
    let opted_out: bool = sqlx::query_scalar(
        "SELECT journal_opted_out FROM accounts
         WHERE id=$1 AND status IN ('active','suspended') FOR NO KEY UPDATE",
    )
    .bind(account)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::Denied)?;
    // Recheck the same session after acquiring the account and journal locks.
    let live: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM web_sessions WHERE id_hash=$1 AND account_id=$2
         AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()
         FOR SHARE",
    )
    .bind(session_hash)
    .bind(account)
    .fetch_optional(&mut *tx)
    .await?;
    if live.is_none() {
        return Err(Error::Denied);
    }
    if !opted_out {
        sqlx::query("UPDATE accounts SET journal_opted_out=true WHERE id=$1")
            .bind(account)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE pd_g9_streams SET admitted=false,blocked=true
             WHERE account_id=$1 AND (admitted OR NOT blocked)",
        )
        .bind(account)
        .execute(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO pd_erasure_jobs(account_id) VALUES($1)")
            .bind(account_key)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
#[path = "opt_out/tests.rs"]
mod tests;
