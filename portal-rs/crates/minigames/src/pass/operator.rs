//! Bounded season publication and release status on the configured staff host.
use super::{repository::publish_definition, web, *};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use oteryn_identity::mfa::{Mfa, SESSION_GRANT_KEY};
use oteryn_web::{
    csrf::CsrfConfig,
    session::{BrowserSession, SessionLayer},
};
use serde::Deserialize;
use sqlx::{PgConnection, PgPool};

const MAX_FORM_BYTES: usize = 256 * 1024;
const ACCESS: [&str; 2] = ["admin.access", "events.publish"];
/// Premium rewards give away paid time, so publishing them also needs the
/// permission that guards every other staff Premium grant.
const PREMIUM: &str = "products.premium.manage";

#[derive(Clone)]
pub(super) struct Operator {
    mfa: Mfa,
    host: String,
    flags: Flags,
}

impl Operator {
    pub(super) fn configured(pool: PgPool, flags: Flags) -> Option<Self> {
        if !flags.enabled || std::env::var("OTERYN_ADMIN_PANEL").as_deref() != Ok("true") {
            return None;
        }
        let host = std::env::var("OTERYN_ADMIN_HOST").ok()?;
        host.parse::<axum::http::uri::Authority>().ok()?;
        Some(Self {
            mfa: Mfa::configured(pool).ok()?,
            host,
            flags,
        })
    }

    pub(super) fn router(&self) -> Router {
        let csrf = CsrfConfig {
            trusted_origins: vec![format!("https://{}", self.host.to_ascii_lowercase())],
            ..CsrfConfig::default()
        };
        let sessions = SessionLayer::new(self.mfa.pool());
        Router::new()
            .route("/{lang}/admin/pass/operator", get(status).post(publish))
            .layer(axum::middleware::from_fn_with_state(
                sessions,
                oteryn_web::session::middleware,
            ))
            // The portal's outer browser configuration trusts the public origin.
            .layer(Extension(csrf))
            .layer(DefaultBodyLimit::max(MAX_FORM_BYTES))
            .layer(tower_http::limit::RequestBodyLimitLayer::new(
                MAX_FORM_BYTES,
            ))
            .layer(axum::middleware::from_fn(web::response_policy))
            .layer(axum::middleware::from_fn_with_state(
                self.clone(),
                staff_host,
            ))
            .layer(axum::middleware::from_fn(crate::browser::deadline))
            .with_state(self.clone())
    }

    fn matches_host(&self, headers: &HeaderMap) -> bool {
        let mut hosts = headers.get_all(header::HOST).iter();
        hosts
            .next()
            .and_then(|host| host.to_str().ok())
            .is_some_and(|host| host.eq_ignore_ascii_case(&self.host))
            && hosts.next().is_none()
    }

    async fn authorize(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        session: &BrowserSession,
    ) -> Result<Uuid> {
        let account = session.account_id().await.ok_or(Error::Denied)?;
        let session_hash = session.identity_hash().await.ok_or(Error::Denied)?;
        platform::AccountAuthority.account(tx, account).await?;
        let grant: Option<String> = sqlx::query_scalar(
            "SELECT s.data->>$3 FROM web_sessions s JOIN accounts a ON a.id=s.account_id
             WHERE s.id_hash=$1 AND s.account_id=$2 AND s.data ? $3
               AND s.idle_expires_at>clock_timestamp() AND s.absolute_expires_at>clock_timestamp()
               AND s.authorization_generation=a.native_security_generation
             FOR SHARE OF s",
        )
        .bind(session_hash)
        .bind(account)
        .bind(SESSION_GRANT_KEY)
        .fetch_optional(&mut **tx)
        .await?
        .flatten();
        let grant = grant.ok_or(Error::Denied)?;
        if !permitted(tx, account, &ACCESS).await?
            || !self
                .mfa
                .satisfied_in_transaction(tx, account, &grant)
                .await?
        {
            return Err(Error::Denied);
        }
        Ok(account)
    }
}

async fn permitted(db: &mut PgConnection, account: Uuid, needed: &[&str]) -> Result<bool> {
    let permissions: Vec<String> = sqlx::query_scalar(
        "SELECT p.permission FROM account_roles r JOIN role_permissions p ON p.role_id=r.role_id
         WHERE r.account_id=$1 AND p.permission=ANY($2) FOR SHARE OF r,p",
    )
    .bind(account)
    .bind(needed)
    .fetch_all(db)
    .await?;
    Ok(needed
        .iter()
        .all(|needed| permissions.iter().any(|p| p == needed)))
}

async fn staff_host(
    State(operator): State<Operator>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if operator.matches_host(request.headers()) {
        let mut response = next.run(request).await;
        response.headers_mut().insert(
            header::CONTENT_SECURITY_POLICY,
            axum::http::HeaderValue::from_static(
                "default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
            ),
        );
        response
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

#[derive(sqlx::FromRow)]
struct ScheduledSeason {
    id: Uuid,
    starts_at: OffsetDateTime,
    ends_at: OffsetDateTime,
    active: bool,
}
#[derive(Template)]
#[template(
    path = "pass/operator.html",
    config = "../../templates/pass/askama.toml"
)]
struct StatusPage {
    lang: String,
    csrf: String,
    paid: bool,
    rewards: bool,
    seasons: Vec<ScheduledSeason>,
    /// Whether this person may publish Premium rewards.
    grants_premium: bool,
    editor: Editor,
    max_reward_days: i32,
    max_season_days: i32,
}
/// What the editor shows again after a post. It is never stored.
#[derive(Default)]
struct Editor {
    draft: String,
    notice: Option<&'static str>,
    // The reward typed but not added.
    kind: String,
    track: String,
    points: String,
    days: String,
}
impl StatusPage {
    fn t(&self, key: &str) -> String {
        web::text(&self.lang, key)
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DefinitionForm {
    #[serde(rename = "_csrf")]
    _csrf: String,
    definition: String,
    /// Forms without a button name publish, as they did before the editor.
    #[serde(default)]
    action: Action,
    // Strings, because a browser posts empty number inputs as empty text.
    #[serde(default)]
    reward_kind: String,
    #[serde(default)]
    reward_track: String,
    #[serde(default)]
    reward_points: String,
    #[serde(default)]
    reward_days: String,
}
#[derive(Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Action {
    #[default]
    Publish,
    AddReward,
}

async fn status(
    Path(lang): Path<String>,
    State(operator): State<Operator>,
    Extension(session): Extension<BrowserSession>,
) -> Response {
    if let Err(status) = web::locale(&lang) {
        return status.into_response();
    }
    operator
        .page(lang, &session, StatusCode::OK, Editor::default())
        .await
}

impl Operator {
    /// The schedule and the editor.
    async fn page(
        &self,
        lang: String,
        session: &BrowserSession,
        status: StatusCode,
        editor: Editor,
    ) -> Response {
        let result = async {
            let pool = self.mfa.pool();
            let mut tx = crate::browser::begin(&pool).await?;
            let account = self.authorize(&mut tx, session).await?;
            let grants_premium = permitted(&mut tx, account, &[PREMIUM]).await?;
            let seasons = sqlx::query_as(
                "SELECT id,starts_at,ends_at,starts_at<=statement_timestamp() AS active
             FROM pass_seasons WHERE ends_at>statement_timestamp()
             ORDER BY starts_at LIMIT 10",
            )
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok::<_, Error>(StatusPage {
                lang: lang.clone(),
                csrf: session.csrf_token().await?,
                paid: self.flags.paid,
                rewards: self.flags.rewards,
                seasons,
                grants_premium,
                editor,
                max_reward_days: PASS_REWARD_MAX_DAYS,
                max_season_days: PASS_SEASON_MAX_DAYS,
            })
        }
        .await;
        match result {
            Ok(page) => match page.render() {
                Ok(html) => (status, axum::response::Html(html)).into_response(),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            },
            Err(error) => web::refusal(lang, error),
        }
    }
}

async fn publish(
    Path(lang): Path<String>,
    State(operator): State<Operator>,
    Extension(session): Extension<BrowserSession>,
    Form(form): Form<DefinitionForm>,
) -> Response {
    if let Err(status) = web::locale(&lang) {
        return status.into_response();
    }
    let (status, editor) = if matches!(form.action, Action::AddReward) {
        match form.with_reward() {
            Ok(draft) => (
                StatusCode::OK,
                Editor {
                    draft,
                    notice: Some("reward-added"),
                    ..Editor::default()
                },
            ),
            Err(error) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                form.again(if matches!(error, Error::RewardsUnavailable) {
                    "rewards-unavailable"
                } else {
                    "reward-invalid"
                }),
            ),
        }
    } else if form.has_pending_reward() {
        // Publication is permanent, so a reward typed but not added stops it.
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            form.again("reward-pending"),
        )
    } else {
        match operator.publish(&session, &form.definition).await {
            Ok(()) => return Redirect::to(&publication_path(&lang)).into_response(),
            // The page checks access again before it shows the draft.
            Err(error) => match web::refused(&error) {
                (status, Some(notice)) => (status, form.again(notice)),
                (_, None) => return web::refusal(lang, error),
            },
        }
    };
    operator.page(lang, &session, status, editor).await
}

fn publication_path(lang: &str) -> String {
    format!("/{lang}/admin/pass/operator")
}

impl Operator {
    async fn publish(&self, session: &BrowserSession, definition: &str) -> Result<()> {
        let pool = self.mfa.pool();
        let mut tx = crate::browser::begin(&pool).await?;
        let actor = self.authorize(&mut tx, session).await?;
        let season = parse_definition(definition)?;
        if season
            .rewards
            .iter()
            .any(|r| r.kind == RewardKind::PremiumTime)
            && !permitted(&mut tx, actor, &[PREMIUM]).await?
        {
            return Err(Error::PremiumPermission);
        }
        if !self.flags.rewards || !season.rewards.iter().all(|r| r.kind.has_delivery()) {
            return Err(Error::RewardsUnavailable);
        }
        publish_definition(&mut tx, &season).await?;
        sqlx::query(
            "INSERT INTO audit_log(actor,action,target,before,after,request_id)
             VALUES ($1,'pass.season.published',$2,'null'::jsonb,$3,$4)",
        )
        .bind(actor)
        .bind(season.id.to_string())
        .bind(serde_json::json!({
            "challenges": season.challenges.len(),
            "rewards": season.rewards.len(),
            "granted": season.rewards.iter().map(|r| serde_json::json!({
                "id": r.id,
                "track": if r.paid { "paid" } else { "free" },
                "points": r.xp,
                "kind": r.kind.key(),
                "premium_days": r.premium_days,
            })).collect::<Vec<_>>(),
        }))
        .bind(Uuid::now_v7())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

impl DefinitionForm {
    /// The editor as it was posted, with the reason it was refused.
    fn again(self, notice: &'static str) -> Editor {
        Editor {
            draft: self.definition,
            notice: Some(notice),
            kind: self.reward_kind,
            track: self.reward_track,
            points: self.reward_points,
            days: self.reward_days,
        }
    }

    fn has_pending_reward(&self) -> bool {
        !self.reward_points.trim().is_empty() || !self.reward_days.trim().is_empty()
    }

    /// The definition with this reward added. The whole result must be valid,
    /// so the season limit is checked as well.
    fn with_reward(&self) -> Result<String> {
        if self.reward_kind != RewardKind::PremiumTime.key() {
            return Err(if self.reward_kind == RewardKind::Cosmetic.key() {
                Error::RewardsUnavailable
            } else {
                Error::Invalid
            });
        }
        let paid = match self.reward_track.as_str() {
            "paid" => true,
            "free" => false,
            _ => return Err(Error::Invalid),
        };
        let points: i64 = self
            .reward_points
            .trim()
            .parse()
            .map_err(|_| Error::Invalid)?;
        let days: i32 = self
            .reward_days
            .trim()
            .parse()
            .map_err(|_| Error::Invalid)?;
        let mut draft: serde_json::Value =
            serde_json::from_str(&self.definition).map_err(|_| Error::Invalid)?;
        draft
            .as_object_mut()
            .ok_or(Error::Invalid)?
            .entry("rewards")
            .or_insert_with(|| serde_json::json!([]))
            .as_array_mut()
            .ok_or(Error::Invalid)?
            .push(serde_json::json!({
                "id": Uuid::now_v7(),
                "paid": paid,
                "xp": points,
                "kind": RewardKind::PremiumTime.key(),
                "premium_days": days,
            }));
        let draft = serde_json::to_string_pretty(&draft).map_err(|_| Error::Invalid)?;
        parse_definition(&draft)?;
        Ok(draft)
    }
}

fn parse_definition(definition: &str) -> Result<Season> {
    let season: Season = serde_json::from_str(definition).map_err(|_| Error::Invalid)?;
    season.validate()?;
    let first_day = season.starts_at.to_offset(time::UtcOffset::UTC).date();
    let last_day = (season.ends_at - time::Duration::NANOSECOND)
        .to_offset(time::UtcOffset::UTC)
        .date();
    let maximum_solves = 3 * (1 + (last_day - first_day).whole_days());
    if season.challenges.iter().any(|challenge| {
        challenge.source == Source::Portal
            && (challenge.metric != PUZZLES_SOLVED || challenge.target > maximum_solves)
    }) {
        return Err(Error::Invalid);
    }
    Ok(season)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_checks_portal_metric_limit_and_definition_shape() -> Result<()> {
        let mut definition = serde_json::json!({
            "id": Uuid::now_v7(),
            "starts_at": "2030-01-01T00:00:00Z",
            "ends_at": "2030-02-12T00:00:00Z",
            "price": 50,
            "challenges": [{
                "id": Uuid::now_v7(), "source": "portal",
                "metric": PUZZLES_SOLVED, "target": 3, "xp": 5,
            }],
            "rewards": [{
                "id": Uuid::now_v7(), "paid": false,
                "xp": 5, "grant_key": "test.frame", "grant_revision": "1",
            }],
        });
        assert_eq!(
            parse_definition(&definition.to_string())?.challenges[0].target,
            3
        );
        definition["challenges"][0]["target"] = 127.into();
        assert!(matches!(
            parse_definition(&definition.to_string()),
            Err(Error::Invalid)
        ));
        definition["challenges"][0]["target"] = 3.into();
        definition["challenges"][0]["metric"] = "arbitrary.metric".into();
        assert!(matches!(
            parse_definition(&definition.to_string()),
            Err(Error::Invalid)
        ));
        definition["challenges"][0]["metric"] = PUZZLES_SOLVED.into();
        definition["account_id"] = Uuid::now_v7().to_string().into();
        assert!(matches!(
            parse_definition(&definition.to_string()),
            Err(Error::Invalid)
        ));
        Ok(())
    }

    #[test]
    fn editor_adds_only_valid_premium_rewards() -> Result<()> {
        let draft = serde_json::json!({
            "id": Uuid::now_v7(),
            "starts_at": "2030-01-01T00:00:00Z",
            "ends_at": "2030-02-12T00:00:00Z",
            "price": 50,
            "challenges": [{
                "id": Uuid::now_v7(), "source": "portal",
                "metric": PUZZLES_SOLVED, "target": 3, "xp": 5,
            }],
        })
        .to_string();
        let form =
            |definition: &str, kind: &str, track: &str, points: &str, days: &str| DefinitionForm {
                _csrf: String::new(),
                definition: definition.into(),
                action: Action::AddReward,
                reward_kind: kind.into(),
                reward_track: track.into(),
                reward_points: points.into(),
                reward_days: days.into(),
            };
        let one = form(&draft, "PREMIUM_TIME", "free", "5", "30").with_reward()?;
        let two = form(&one, "PREMIUM_TIME", "paid", " 4 ", "26").with_reward()?;
        let season = parse_definition(&two)?;
        assert_eq!(
            season
                .rewards
                .iter()
                .map(|r| (r.kind, r.paid, r.xp, r.premium_days))
                .collect::<Vec<_>>(),
            [
                (RewardKind::PremiumTime, false, 5, Some(30)),
                (RewardKind::PremiumTime, true, 4, Some(26)),
            ]
        );
        for (definition, kind, track, points, days) in [
            (two.as_str(), "PREMIUM_TIME", "free", "5", "1"),
            (&draft, "PREMIUM_TIME", "free", "5", "31"),
            (&draft, "PREMIUM_TIME", "free", "5", "0"),
            (&draft, "PREMIUM_TIME", "free", "5", ""),
            (&draft, "PREMIUM_TIME", "free", "", "7"),
            (&draft, "PREMIUM_TIME", "free", "6", "7"),
            (&draft, "PREMIUM_TIME", "both", "5", "7"),
            (&draft, "COINS", "free", "5", "7"),
            ("[]", "PREMIUM_TIME", "free", "5", "7"),
            ("", "PREMIUM_TIME", "free", "5", "7"),
        ] {
            assert!(
                matches!(
                    form(definition, kind, track, points, days).with_reward(),
                    Err(Error::Invalid)
                ),
                "{kind} {track} {points} {days}"
            );
        }
        assert!(matches!(
            form(&draft, "COSMETIC", "free", "5", "").with_reward(),
            Err(Error::RewardsUnavailable)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn staff_publication_and_schedule_use_current_permission()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use super::super::tests::Db;
        use axum::{
            body::{Body, to_bytes},
            http::Request,
        };
        use oteryn_web::session::{self, PrivilegeChange, SessionKey};
        use time::{Duration, format_description::well_known::Rfc3339};
        use tower::ServiceExt;

        let db = Db::required().await?;
        let account = db.account;
        let grant = "7b".repeat(32);
        sqlx::query(
            "WITH enrolled AS (
               INSERT INTO account_mfa_totp(account_id,secret,confirmed)
               VALUES ($1,decode('00','hex'),true) RETURNING generation
             )
             INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
             SELECT sha256(convert_to($2,'UTF8')),$1,enrolled.generation,
               sha256(convert_to(a.password_hash,'UTF8')),'grant',now()+interval '1 hour'
             FROM enrolled JOIN accounts a ON a.id=$1",
        ).bind(account).bind(&grant).execute(&db.pool).await?;
        let generation: i64 =
            sqlx::query_scalar("SELECT native_security_generation FROM accounts WHERE id=$1")
                .bind(account)
                .fetch_one(&db.pool)
                .await?;
        let login = Router::new().route(
            "/test-login",
            get(move |Extension(session): Extension<BrowserSession>| {
                let grant = grant.clone();
                async move {
                    let result = async {
                        session::rotate(
                            &session,
                            PrivilegeChange::AuthorizedLogin(account, generation),
                        )
                        .await?;
                        session
                            .set(SessionKey::new(SESSION_GRANT_KEY), &grant)
                            .await?;
                        session.csrf_token().await
                    }
                    .await;
                    result.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
                }
            }),
        );
        let login = login.layer(axum::middleware::from_fn_with_state(
            SessionLayer::new(db.pool.clone()),
            session::middleware,
        ));
        let response = login
            .oneshot(Request::get("/test-login").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()?
            .split(';')
            .next()
            .ok_or("cookie")?
            .to_owned();
        let csrf = String::from_utf8(to_bytes(response.into_body(), 4096).await?.to_vec())?;

        let mut operator = Operator {
            mfa: Mfa::new(db.pool.clone(), [7; 32]),
            host: "staff.example.invalid".into(),
            flags: Flags {
                enabled: true,
                ..Flags::default()
            },
        };
        let trusted = Extension(CsrfConfig {
            trusted_origins: vec!["https://public.example.invalid".into()],
            ..CsrfConfig::default()
        });
        let rewards_off = operator.router().layer(trusted.clone());
        operator.flags.rewards = true;
        let app = operator.router().layer(trusted);
        let path = "/en/admin/pass/operator";
        let season = Uuid::now_v7();
        let start = OffsetDateTime::now_utc() + Duration::days(45);
        let definition = serde_json::json!({
            "id": season,
            "starts_at": start.format(&Rfc3339)?,
            "ends_at": (start + Duration::days(42)).format(&Rfc3339)?,
            "price": 50,
            "challenges": [{
                "id": Uuid::now_v7(), "source": "portal",
                "metric": PUZZLES_SOLVED, "target": 3, "xp": 5,
            }],
            "rewards": [{
                "id": Uuid::now_v7(), "paid": false,
                "xp": 5, "kind": "PREMIUM_TIME", "premium_days": 7,
            }],
        });
        let mut cosmetic = definition.clone();
        cosmetic["rewards"][0] = serde_json::json!({
            "id": Uuid::now_v7(), "paid": false,
            "xp": 5, "grant_key": "test.frame", "grant_revision": "1",
        });
        let cosmetic = cosmetic.to_string();
        let post_to = |app: &Router,
                       definition: &str,
                       origin: &str,
                       editor: &str|
         -> std::result::Result<_, axum::http::Error> {
            let body = format!(
                "_csrf={csrf}&definition={}{editor}",
                definition.replace('+', "%2B").replace('&', "%26")
            );
            Ok(app.clone().oneshot(
                Request::post(path)
                    .header(header::HOST, &operator.host)
                    .header(header::ORIGIN, origin)
                    .header(header::COOKIE, &cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body))?,
            ))
        };
        let post_from = |definition: &str, origin: &str| post_to(&app, definition, origin, "");
        let post = |definition: &str| post_from(definition, "https://staff.example.invalid");
        let definition = definition.to_string();
        assert_eq!(post(&definition)?.await?.status(), StatusCode::FORBIDDEN);
        let granted = sqlx::query(
            "INSERT INTO account_roles (account_id,role_id)
             SELECT $1,id FROM roles WHERE key='content_editor'",
        )
        .bind(account)
        .execute(&db.pool)
        .await?;
        assert_eq!(granted.rows_affected(), 1);
        assert_eq!(
            post("{}")?.await?.status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            post_from(&definition, "https://public.example.invalid")?
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        let staff = "https://staff.example.invalid";
        // A content editor publishes seasons, but not ones that give Premium.
        let explained = web::text("en", "premium-permission");
        let refused = post(&definition)?.await?;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let html = String::from_utf8(to_bytes(refused.into_body(), 64000).await?.to_vec())?;
        assert!(html.contains(&format!("<p role=\"alert\">{explained}</p>")));
        assert!(html.contains(&season.to_string()), "the draft is kept");
        assert!(!html.contains("name=\"reward_kind\""));
        // A cosmetic season stops at its delivery, not at the permission.
        let response = post(&cosmetic)?.await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let html = String::from_utf8(to_bytes(response.into_body(), 64000).await?.to_vec())?;
        assert!(html.contains(&web::text("en", "rewards-unavailable")));
        let role: Uuid = sqlx::query_scalar(
            "INSERT INTO roles (id,key) VALUES (uuidv7(),'pass_premium_test') RETURNING id",
        )
        .fetch_one(&db.pool)
        .await?;
        sqlx::query("INSERT INTO role_permissions (role_id,permission) VALUES ($1,$2)")
            .bind(role)
            .bind(PREMIUM)
            .execute(&db.pool)
            .await?;
        sqlx::query("INSERT INTO account_roles (account_id,role_id) VALUES ($1,$2)")
            .bind(account)
            .bind(role)
            .execute(&db.pool)
            .await?;
        for (app, definition) in [(&rewards_off, &definition), (&app, &cosmetic)] {
            let response = post_to(app, definition, staff, "")?.await?;
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let html = String::from_utf8(to_bytes(response.into_body(), 64000).await?.to_vec())?;
            assert!(html.contains(&web::text("en", "rewards-unavailable")));
            assert!(html.contains(&season.to_string()), "the draft is kept");
        }
        // Adding a reward returns the longer draft and stores nothing. A refused
        // reward stays in the editor.
        for (editor, status, notice, kept) in [
            (
                "&action=add-reward&reward_kind=PREMIUM_TIME&reward_track=paid&reward_points=5&reward_days=9",
                StatusCode::OK,
                "reward-added",
                None,
            ),
            (
                "&action=add-reward&reward_kind=PREMIUM_TIME&reward_track=paid&reward_points=5&reward_days=31",
                StatusCode::UNPROCESSABLE_ENTITY,
                "reward-invalid",
                Some(("5", "31")),
            ),
            (
                "&action=publish&reward_kind=PREMIUM_TIME&reward_track=paid&reward_points=&reward_days=9",
                StatusCode::UNPROCESSABLE_ENTITY,
                "reward-pending",
                Some(("", "9")),
            ),
        ] {
            let response = post_to(&app, &definition, staff, editor)?.await?;
            assert_eq!(response.status(), status);
            let html = String::from_utf8(to_bytes(response.into_body(), 64000).await?.to_vec())?;
            assert!(html.contains(&web::text("en", notice)));
            assert!(html.contains(&season.to_string()));
            let (points, days) = kept.unwrap_or_default();
            assert!(html.contains(&format!("step=\"1\" value=\"{points}\">")));
            assert!(html.contains(&format!("step=\"1\" value=\"{days}\">")));
            assert_eq!(
                html.contains("<option value=\"paid\" selected>"),
                kept.is_some()
            );
            assert_eq!(
                html.matches("PREMIUM_TIME").count(),
                // The select option, the first reward and, when added, the second.
                if status == StatusCode::OK { 3 } else { 2 }
            );
        }
        let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM pass_seasons WHERE id=$1")
            .bind(season)
            .fetch_one(&db.pool)
            .await?;
        assert_eq!(stored, 0);
        assert_eq!(post(&definition)?.await?.status(), StatusCode::SEE_OTHER);
        let replay = post(&definition)?.await?;
        assert_eq!(replay.status(), StatusCode::CONFLICT);
        let html = String::from_utf8(to_bytes(replay.into_body(), 64000).await?.to_vec())?;
        assert!(html.contains(&web::text("en", "conflict")));
        let response = app
            .oneshot(
                Request::get(path)
                    .header(header::HOST, &operator.host)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 64000).await?.to_vec())?;
        assert!(html.contains(&season.to_string()));
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE target=$1 AND actor=$2 AND action='pass.season.published'")
            .bind(season.to_string()).bind(account).fetch_one(&db.pool).await?;
        assert_eq!(count, 1);
        let granted: serde_json::Value = sqlx::query_scalar(
            "SELECT after->'granted'->0 FROM audit_log WHERE target=$1 AND action='pass.season.published'",
        )
        .bind(season.to_string())
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(granted["kind"], "PREMIUM_TIME");
        assert_eq!(granted["premium_days"], 7);
        db.close().await
    }
}
