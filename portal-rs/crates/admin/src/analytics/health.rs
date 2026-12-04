//! Feed coverage and provenance for one world, without reading aggregate cells.
use super::*;
use axum::http::header;

const FAMILIES: [wire::Family; 11] = [
    wire::Family::CreatureKillsDaily,
    wire::Family::BossKillsDaily,
    wire::Family::PlayerDeathsDaily,
    wire::Family::WorldActivityHourly,
    wire::Family::CharactersCreatedDaily,
    wire::Family::LevelDistributionDaily,
    wire::Family::EconomyCirculationDaily,
    wire::Family::EconomyFlowsDaily,
    wire::Family::EconomyMarketDaily,
    wire::Family::EconomyTradesDaily,
    wire::Family::EconomyStoreDaily,
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HealthSelection {
    world: Option<Uuid>,
}

#[derive(serde::Serialize, sqlx::FromRow)]
struct Feed {
    family: String,
    state: String,
    correction: String,
    bucket_start: String,
    bucket_end: String,
    retained_after: String,
    epoch: Option<String>,
    revision: Option<String>,
    complete_through: Option<String>,
    watermark_age_seconds: Option<i64>,
}

#[derive(Template)]
#[template(path = "admin/analytics_health.html", config = "src/web_askama.toml")]
struct Page {
    lang: &'static str,
    title: &'static str,
    world: String,
    policy: String,
    feeds: Vec<Feed>,
    can_view_economy: bool,
}

impl Page {
    fn utc(&self, timestamp: &str) -> String {
        super::utc(timestamp)
    }
}

fn world(query: Option<&str>) -> Result<Option<Uuid>, ()> {
    let query = query.unwrap_or_default();
    if query.len() > 512 {
        return Err(());
    }
    let selection: HealthSelection = serde_urlencoded::from_str(query).map_err(|_| ())?;
    if selection.world.is_some_and(|id| id.get_version_num() != 7) {
        return Err(());
    }
    Ok(selection.world)
}

async fn feeds(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    config: &Config,
    world: Uuid,
    now: i64,
) -> Result<Vec<Feed>, sqlx::Error> {
    let families = FAMILIES
        .iter()
        .map(|family| {
            json!({
                "family": family,
                "bucket_seconds": family.interval(),
                "retention_seconds": family.retention(),
            })
        })
        .collect::<Vec<_>>();
    sqlx::query_as(include_str!("health.sql"))
        .bind(&config.authority)
        .bind(&config.privacy)
        .bind(world)
        .bind(now)
        .bind(json!(families))
        .fetch_all(&mut **tx)
        .await
}

pub(super) async fn read<I: StaffSession, A: AccountStateReader>(
    s: Arc<Context<I, A>>,
    request: Request,
    context: AuditContext,
) -> Response {
    let world = match world(request.uri().query()) {
        Ok(world) => world,
        Err(()) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let Ok(mut tx) = read_transaction(&s.pool).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Ok(now) = i64::try_from(super::super::now()) else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let feeds = match world {
        Some(world) => match feeds(&mut tx, &s.config, world, now).await {
            Ok(feeds) => feeds,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        },
        None => Vec::new(),
    };
    let metadata = json!({
        "world": world,
        "privacy_policy_revision": s.config.privacy,
        "as_of": now.to_string(),
        "feeds": feeds,
    });
    let Ok(request) = audit_read(tx, request, context, metadata).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if request.uri().path().ends_with("/data") {
        return axum::Json(json!({
            "state": if feeds.iter().any(|feed| feed.state == "covered") {
                "available"
            } else {
                "unavailable"
            },
            "world": world,
            "as_of": now.to_string(),
            "feeds": feeds,
        }))
        .into_response();
    }
    let english = request
        .headers()
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("en"));
    let page = Page {
        lang: if english { "en" } else { "pl" },
        title: if english {
            "Analytics feed health"
        } else {
            "Stan źródeł analitycznych"
        },
        world: world.map(|id| id.to_string()).unwrap_or_default(),
        policy: s.config.privacy.clone(),
        feeds,
        can_view_economy: request
            .extensions()
            .get::<PlatformAnalytics>()
            .is_some_and(|scope| scope.0),
    };
    match page.render() {
        Ok(html) => Html(html).into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}
