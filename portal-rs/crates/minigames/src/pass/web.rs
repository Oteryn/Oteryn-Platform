//! Authenticated, private browser surface. Production adapters deny by default.
use super::*;
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{DefaultBodyLimit, Path, State},
    http::{Method, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
};
use fluent_bundle::{FluentBundle, FluentResource};
use oteryn_web::{
    csrf::CsrfConfig,
    session::{BrowserSession, SessionLayer, SignedInSession},
};
use serde::Deserialize;
use sqlx::PgPool;
use std::sync::Arc;

#[derive(Template)]
#[template(path = "pass/page.html", config = "../../templates/pass/askama.toml")]
struct Page {
    lang: String,
    title: String,
    unavailable: String,
    check_purchase: Option<String>,
    xp_label: String,
    price_label: String,
    buy_label: String,
    claim_label: String,
    free_label: String,
    paid_label: String,
    claimed_label: String,
    journal_label: String,
    portal_label: String,
    challenges_label: String,
    rewards_label: String,
    end_label: String,
    csrf: String,
    operation: Uuid,
    overview: Option<Overview>,
    past: Vec<PastReward>,
    show_puzzles_link: bool,
}
pub(super) fn text(lang: &str, id: &str) -> String {
    let source = if lang == "pl" {
        include_str!("../../../../templates/pass/pl.ftl")
    } else {
        include_str!("../../../../templates/pass/en.ftl")
    };
    let locale = if lang == "pl" { "pl" } else { "en" };
    let Ok(language) = locale.parse() else {
        return String::new();
    };
    let mut bundle = FluentBundle::new(vec![language]);
    let Ok(resource) = FluentResource::try_new(source.to_owned()) else {
        return String::new();
    };
    if bundle.add_resource(resource).is_err() {
        return String::new();
    }
    let Some(pattern) = bundle.get_message(id).and_then(|m| m.value()) else {
        return String::new();
    };
    bundle
        .format_pattern(pattern, None, &mut vec![])
        .into_owned()
}
impl Page {
    fn new(lang: String, csrf: String, overview: Option<Overview>) -> Self {
        Self::new_from(lang, csrf, overview, &|key| std::env::var_os(key))
    }

    fn new_from(
        lang: String,
        csrf: String,
        overview: Option<Overview>,
        lookup: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    ) -> Self {
        Self {
            title: text(&lang, "title"),
            unavailable: text(&lang, "unavailable"),
            check_purchase: None,
            xp_label: text(&lang, "xp"),
            price_label: text(&lang, "price"),
            buy_label: text(&lang, "buy"),
            claim_label: text(&lang, "claim"),
            free_label: text(&lang, "free"),
            paid_label: text(&lang, "paid"),
            claimed_label: text(&lang, "claimed"),
            journal_label: text(&lang, "journal"),
            portal_label: text(&lang, "portal"),
            challenges_label: text(&lang, "challenges"),
            rewards_label: text(&lang, "rewards"),
            end_label: text(&lang, "ends"),
            lang,
            csrf,
            operation: Uuid::now_v7(),
            overview,
            past: Vec::new(),
            show_puzzles_link: crate::puzzles::configured_flags_from(lookup).daily_puzzles,
        }
    }
    fn t(&self, key: &str) -> String {
        text(&self.lang, key)
    }
    fn response(self, status: StatusCode) -> Response {
        match self.render() {
            Ok(html) => (
                status,
                [(header::CACHE_CONTROL, "private, no-store")],
                Html(html),
            )
                .into_response(),
            Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }
}
/// This router is usable only with trusted server-side adapters. Browser
/// requests never carry account IDs, prices, XP or evidence assertions.
pub fn router<A: Authority + 'static, P: Payment + 'static, R: Rewards + 'static>(
    pool: PgPool,
    passes: Passes<A, P, R>,
    flags: Flags,
    csrf: CsrfConfig,
) -> Router {
    if !flags.enabled {
        return Router::new();
    }
    let mut sessions = SessionLayer::new(pool);
    sessions.csrf = csrf;
    Router::new()
        .route(
            "/{lang}/pass",
            get(page::<A, P, R>).layer(axum::middleware::from_fn_with_state(
                sessions.clone(),
                oteryn_web::session::read_only_middleware,
            )),
        )
        .merge(
            Router::new()
                .route(
                    "/{lang}/pass/{season}/buy",
                    axum::routing::post(buy::<A, P, R>),
                )
                .route(
                    "/{lang}/pass/{season}/claim",
                    axum::routing::post(claim::<A, P, R>),
                )
                .route(
                    "/{lang}/pass/{season}/progress",
                    axum::routing::post(sync_puzzles::<A, P, R>),
                )
                .layer(axum::middleware::from_fn_with_state(
                    sessions,
                    oteryn_web::session::middleware,
                )),
        )
        .layer(axum::middleware::from_fn(response_policy))
        .layer(DefaultBodyLimit::max(4096))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(4096))
        .layer(axum::middleware::from_fn(crate::browser::deadline))
        .with_state(Arc::new(passes))
}
/// Platform progress uses the account authority. Spending and Premium rewards
/// stay testing-only, and cosmetics wait for the Game contract.
/// The second result reports whether the staff publication route was mounted.
pub fn configured_router(pool: PgPool) -> (Router, bool) {
    let enabled = std::env::var("OTERYN_SEASON_PASS_ENABLED").as_deref() == Ok("true");
    let testing = std::env::var("OTERYN_ENV").as_deref() == Ok("testing");
    let flags = Flags {
        enabled,
        paid: enabled
            && testing
            && std::env::var("OTERYN_SEASON_PASS_WALLET_ENABLED").as_deref() == Ok("true"),
        // Premium days need the Premium ledger, so its flag must be on too.
        rewards: enabled
            && testing
            && std::env::var("OTERYN_SEASON_PASS_REWARDS_ENABLED").as_deref() == Ok("true")
            && std::env::var("OTERYN_PREMIUM_ENABLED").as_deref() == Ok("true"),
    };
    let csrf = CsrfConfig {
        trusted_origins: std::env::var("OTERYN_PUBLIC_ORIGIN")
            .ok()
            .into_iter()
            .collect(),
        ..CsrfConfig::default()
    };
    let payment = platform::payment(pool.clone(), flags.paid);
    let passes = Passes::new(
        pool.clone(),
        flags,
        platform::AccountAuthority,
        payment,
        platform::PremiumRewards::new(pool.clone(), flags.rewards),
    );
    let operator = operator::Operator::configured(pool.clone(), flags);
    let player = router(pool, passes, flags, csrf);
    if let Some(operator) = operator {
        (player.merge(operator.router()), true)
    } else {
        (player, false)
    }
}
pub(super) async fn response_policy(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let purchase = purchase_language(&request);
    let lang = if request.uri().path().starts_with("/pl/") {
        "pl"
    } else {
        "en"
    }
    .to_owned();
    let mut response = next.run(request).await;
    let rendered = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().starts_with(b"text/html"));
    if !rendered && (response.status().is_client_error() || response.status().is_server_error()) {
        response = if let Some(lang) = purchase.filter(|_| response.status().is_server_error()) {
            uncertain_purchase(lang, response.status())
        } else {
            Page::new(lang, String::new(), None).response(response.status())
        };
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("private, no-store"),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        axum::http::HeaderValue::from_static("nosniff"),
    );
    response
}
pub(crate) fn purchase_language(request: &axum::extract::Request) -> Option<&'static str> {
    if request.method() != Method::POST {
        return None;
    }
    let mut segments = request.uri().path().split('/').skip(1);
    let lang = match segments.next()? {
        "pl" => "pl",
        "en" => "en",
        _ => return None,
    };
    match (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) {
        (Some("pass"), Some(_), Some("buy"), None) => Some(lang),
        _ => None,
    }
}

pub(crate) fn uncertain_purchase(lang: &str, status: StatusCode) -> Response {
    let mut page = Page::new(lang.to_owned(), String::new(), None);
    page.unavailable = text(lang, "purchase-unknown");
    page.check_purchase = Some(text(lang, "check-purchase"));
    page.response(status)
}

pub(super) fn locale(lang: &str) -> std::result::Result<(), StatusCode> {
    if matches!(lang, "pl" | "en") {
        Ok(())
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}
/// The status and message of a refusal. The message is missing when the cause is
/// not for the reader.
pub(super) fn refused(error: &Error) -> (StatusCode, Option<&'static str>) {
    let status = match error {
        Error::Disabled => StatusCode::NOT_FOUND,
        Error::Invalid => StatusCode::UNPROCESSABLE_ENTITY,
        Error::Denied | Error::PremiumPermission => StatusCode::FORBIDDEN,
        Error::Conflict | Error::RewardsUnavailable | Error::PremiumLimit => StatusCode::CONFLICT,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    };
    let message = match error {
        Error::Conflict => Some("conflict"),
        Error::Invalid => Some("invalid"),
        Error::Denied => Some("denied"),
        Error::RewardsUnavailable => Some("rewards-unavailable"),
        Error::PremiumLimit => Some("premium-limit"),
        Error::PremiumPermission => Some("premium-permission"),
        Error::Disabled | Error::Unavailable | Error::Database(_) => None,
    };
    (status, message)
}
pub(super) fn refusal(lang: String, error: Error) -> Response {
    let (status, message) = refused(&error);
    let mut page = Page::new(lang, String::new(), None);
    if let Some(message) = message {
        page.unavailable = page.t(message);
    }
    page.response(status)
}
async fn page<A: Authority, P: Payment, R: Rewards>(
    Path(lang): Path<String>,
    State(passes): State<Arc<Passes<A, P, R>>>,
    session: Option<Extension<SignedInSession>>,
) -> Response {
    if let Err(status) = locale(&lang) {
        return status.into_response();
    }
    let Some(Extension(session)) = session else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let (overview, status) = match passes.overview(session.account_id).await {
        Ok(view) => (Some(view), StatusCode::OK),
        Err(Error::Unavailable) => (None, StatusCode::SERVICE_UNAVAILABLE),
        Err(error) => return refusal(lang, error),
    };
    let past = match passes.past_rewards(session.account_id).await {
        Ok(past) => past,
        Err(error) => return refusal(lang, error),
    };
    let mut page = Page::new(lang, session.csrf, overview);
    // Between seasons the page still serves rewards earned earlier.
    let status = if past.is_empty() {
        status
    } else {
        page.unavailable = page.t("no-active-season");
        StatusCode::OK
    };
    page.past = past;
    page.response(status)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BuyForm {
    #[serde(rename = "_csrf")]
    _csrf: String,
    operation: Uuid,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimForm {
    #[serde(rename = "_csrf")]
    _csrf: String,
    operation: Uuid,
    reward: Uuid,
}
async fn buy<A: Authority, P: Payment, R: Rewards>(
    Path((lang, season)): Path<(String, Uuid)>,
    State(passes): State<Arc<Passes<A, P, R>>>,
    Extension(session): Extension<BrowserSession>,
    Form(form): Form<BuyForm>,
) -> Response {
    if let Err(status) = locale(&lang) {
        return status.into_response();
    }
    let Some(account) = session.account_id().await else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    match passes
        .buy_with_session(account, season, form.operation, Some(&session))
        .await
    {
        Ok(_) => Redirect::to(&format!("/{lang}/pass")).into_response(),
        Err(Error::Database(_) | Error::Unavailable) => {
            uncertain_purchase(&lang, StatusCode::SERVICE_UNAVAILABLE)
        }
        Err(error) => refusal(lang, error),
    }
}
async fn claim<A: Authority, P: Payment, R: Rewards>(
    Path((lang, season)): Path<(String, Uuid)>,
    State(passes): State<Arc<Passes<A, P, R>>>,
    Extension(session): Extension<BrowserSession>,
    Form(form): Form<ClaimForm>,
) -> Response {
    if let Err(status) = locale(&lang) {
        return status.into_response();
    }
    let Some(account) = session.account_id().await else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    match passes
        .claim_with_session(account, season, form.reward, form.operation, Some(&session))
        .await
    {
        Ok(_) => Redirect::to(&format!("/{lang}/pass")).into_response(),
        Err(error) => refusal(lang, error),
    }
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProgressForm {
    #[serde(rename = "_csrf")]
    _csrf: String,
    challenge: Uuid,
}
async fn sync_puzzles<A: Authority, P: Payment, R: Rewards>(
    Path((lang, season)): Path<(String, Uuid)>,
    State(passes): State<Arc<Passes<A, P, R>>>,
    Extension(session): Extension<BrowserSession>,
    Form(form): Form<ProgressForm>,
) -> Response {
    if let Err(status) = locale(&lang) {
        return status.into_response();
    }
    let Some(account) = session.account_id().await else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    match passes
        .sync_puzzles_with_session(account, season, form.challenge, Some(&session))
        .await
    {
        Ok(_) => Redirect::to(&format!("/{lang}/pass")).into_response(),
        Err(error) => refusal(lang, error),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_journal_progress_has_no_numeric_value() -> std::result::Result<(), askama::Error> {
        let view = Overview {
            can_buy: false,
            deliverable: true,
            season: Uuid::now_v7(),
            ends_at: time::OffsetDateTime::now_utc(),
            price: 10,
            progress: Progress { xp: 0, paid: false },
            challenges: vec![ChallengeView {
                definition: Challenge {
                    id: Uuid::now_v7(),
                    source: Source::Journal,
                    metric: "test.metric".into(),
                    target: 2,
                    xp: 5,
                },
                amount: 0,
            }],
            rewards: Vec::new(),
        };
        let html = Page::new("en".into(), String::new(), Some(view)).render()?;
        assert!(html.contains("Game journal challenge"));
        assert!(!html.contains("0 / 2"));
        Ok(())
    }

    #[test]
    fn pass_puzzle_link_requires_effective_world() -> std::result::Result<(), askama::Error> {
        let view = Overview {
            can_buy: false,
            deliverable: true,
            season: Uuid::now_v7(),
            ends_at: time::OffsetDateTime::now_utc(),
            price: 10,
            progress: Progress { xp: 0, paid: false },
            challenges: vec![ChallengeView {
                definition: Challenge {
                    id: Uuid::now_v7(),
                    source: Source::Portal,
                    metric: PUZZLES_SOLVED.into(),
                    target: 2,
                    xp: 5,
                },
                amount: 0,
            }],
            rewards: Vec::new(),
        };
        for lang in ["pl", "en"] {
            for (daily_puzzles, legacy, shown) in [
                ("true", "0", false),
                ("false", "1", false),
                ("true", "1", true),
            ] {
                let html =
                    Page::new_from(
                        lang.into(),
                        String::new(),
                        Some(view.clone()),
                        &|key| match key {
                            "OTERYN_DAILY_PUZZLES_ENABLED" => Some(daily_puzzles.into()),
                            "OTERYN_WORLD_ENABLED" => Some("true".into()),
                            "PORTAL_WORLD_ENABLED" => Some(legacy.into()),
                            _ => None,
                        },
                    )
                    .render()?;
                assert_eq!(html.contains(&format!("href=\"/{lang}/puzzles\"")), shown);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn reward_pages_show_exact_days_and_clear_refusals()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let reward = |claim, eligible| RewardView {
            operation: Uuid::now_v7(),
            definition: Reward {
                id: Uuid::now_v7(),
                paid: true,
                xp: 5,
                kind: RewardKind::PremiumTime,
                grant_key: PREMIUM_KEY.into(),
                grant_revision: PREMIUM_REVISION.into(),
                premium_days: Some(9),
            },
            claim,
            eligible,
        };
        let claim = Claim {
            operation: Uuid::now_v7(),
            delivery: Uuid::now_v7(),
        };
        let view = |deliverable, reward| Overview {
            can_buy: deliverable,
            deliverable,
            season: Uuid::now_v7(),
            ends_at: time::OffsetDateTime::now_utc(),
            price: 10,
            progress: Progress { xp: 0, paid: false },
            challenges: Vec::new(),
            rewards: vec![reward],
        };
        for lang in ["pl", "en"] {
            let days = format!("{}: 9", text(lang, "premium-days"));
            let page = |overview| Page::new(lang.into(), String::new(), overview);
            let open = page(Some(view(true, reward(None, false)))).render()?;
            assert!(open.contains(&days) && open.contains("/buy\""));
            let closed = page(Some(view(false, reward(None, false)))).render()?;
            assert!(closed.contains(&days) && !closed.contains("/buy\""));
            assert!(closed.contains(&text(lang, "rewards-unavailable")));
            let claimed = page(Some(view(true, reward(Some(claim), false)))).render()?;
            assert!(claimed.contains(&text(lang, "premium-added")));

            // Only Premium outlives the season, so only Premium is said to be kept.
            let kept = text(lang, "reward-kept");
            for (kind, shown) in [
                (RewardKind::PremiumTime, true),
                (RewardKind::Cosmetic, false),
            ] {
                let mut earned = reward(None, false);
                earned.definition.kind = kind;
                earned.definition.premium_days = shown.then_some(9);
                let mut overview = view(false, earned);
                overview.progress = Progress { xp: 5, paid: true };
                let html = page(Some(overview)).render()?;
                assert!(html.contains(&text(lang, "reward-earned")));
                assert_eq!(html.contains(&kept), shown);
            }

            let season = Uuid::now_v7();
            let mut between = page(None);
            between.past = vec![PastReward {
                season,
                reward: reward(None, true),
            }];
            let between = between.render()?;
            assert!(between.contains(&days));
            assert!(between.contains(&format!("/{lang}/pass/{season}/claim")));

            for (error, message) in [
                (Error::RewardsUnavailable, "rewards-unavailable"),
                (Error::PremiumLimit, "premium-limit"),
            ] {
                let response = refusal(lang.into(), error);
                assert_eq!(response.status(), StatusCode::CONFLICT);
                let html = axum::body::to_bytes(response.into_body(), 64000).await?;
                let message = text(lang, message);
                assert!(!message.is_empty());
                assert!(String::from_utf8(html.to_vec())?.contains(&message));
            }
        }
        Ok(())
    }

    #[test]
    fn unavailable_page_has_both_locales_and_mobile_viewport()
    -> std::result::Result<(), askama::Error> {
        for lang in ["pl", "en"] {
            let page = Page::new(lang.into(), String::new(), None);
            assert!(!page.title.is_empty());
            assert!(!page.unavailable.is_empty());
            let html = page.render()?;
            assert!(html.contains("width=device-width"));
            assert!(html.contains("role=\"status\""));
            assert!(html.contains(&format!("lang=\"{lang}\"")));
            assert!(!html.contains("<form"));
        }
        Ok(())
    }
}
