use super::*;
use crate::world_directories::WorldPicker;
use askama::Template;
use axum::{
    extract::{OriginalUri, RawQuery},
    response::Html,
    routing::get,
};
use std::{future::Future, pin::Pin};
#[derive(Debug)]
pub enum Unavailable {
    Evidence,
    Database,
}
#[derive(Debug, Clone)]
pub struct MemberRef {
    pub character_id: String,
    pub guild_id: String,
    pub world_id: String,
    pub name: String,
}
pub type VisibilityResult<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<bool>, Unavailable>> + Send + 'a>>;
/// True requires current same-epoch, same-world eligible profile evidence by stable
/// CharacterId and current Platform profile/guild visibility. Name is only a
/// consistency check. Unknown evidence must return false or an error.
pub trait PublicVisibility: Send + Sync {
    fn visible_batch<'a>(
        &'a self,
        epoch: &'a str,
        members: &'a [MemberRef],
    ) -> VisibilityResult<'a>;
}
#[cfg(test)]
pub(super) struct FailClosed;
#[cfg(test)]
impl PublicVisibility for FailClosed {
    fn visible_batch<'a>(&'a self, _: &'a str, _: &'a [MemberRef]) -> VisibilityResult<'a> {
        Box::pin(async { Err(Unavailable::Evidence) })
    }
}
#[derive(Clone, Debug, Default)]
pub struct Config {
    pub enabled: bool,
    pub source_authority: String,
}
#[derive(Clone)]
struct Guilds {
    serving_qualified: bool,
    db: PgPool,
    visibility: Arc<dyn PublicVisibility>,
    config: Config,
}
pub fn router(db: PgPool, visibility: Arc<dyn PublicVisibility>, config: Config) -> Router {
    router_with_qualification(db, visibility, config, true)
}
pub(crate) fn router_with_qualification(
    db: PgPool,
    visibility: Arc<dyn PublicVisibility>,
    config: Config,
    serving_qualified: bool,
) -> Router {
    Router::new()
        .route("/guilds", get(page))
        .route("/guilds/{name}", get(page))
        .route("/pl/guilds", get(page))
        .route("/pl/guilds/{name}", get(page))
        .route("/en/guilds", get(page))
        .route("/en/guilds/{name}", get(page))
        .with_state(Guilds {
            serving_qualified,
            db,
            visibility,
            config,
        })
        .layer(axum::middleware::from_fn(headers))
}
async fn headers(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let mut response = next.run(request).await;
    for (name, value) in [
        ("cache-control", "private, no-store"),
        (
            "content-security-policy",
            "default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'",
        ),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "strict-origin-when-cross-origin"),
    ] {
        response.headers_mut().insert(
            axum::http::HeaderName::from_static(name),
            axum::http::HeaderValue::from_static(value),
        );
    }
    response
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Query {
    world: Option<String>,
    q: Option<String>,
    page: Option<usize>,
}
struct Member {
    name: String,
    rank: String,
    joined: String,
}
struct Guild {
    name: String,
    world: String,
    href: String,
    state: String,
    founded: String,
    members: Vec<Member>,
}
#[derive(Template)]
#[template(path = "guilds/page.html", config = "src/guilds_askama.toml")]
struct Page {
    lang: &'static str,
    labels: Vec<String>,
    unavailable: bool,
    detail: bool,
    search: String,
    guilds: Vec<Guild>,
    previous: String,
    next: String,
    base: String,
    back: String,
    picker: WorldPicker,
}
fn labels(en: bool) -> Vec<String> {
    let source = if en {
        include_str!("../../../templates/guilds/en.ftl")
    } else {
        include_str!("../../../templates/guilds/pl.ftl")
    };
    let mut bundle = fluent_bundle::FluentBundle::new(vec![if en {
        unic_langid::langid!("en")
    } else {
        unic_langid::langid!("pl")
    }]);
    if let Ok(resource) = fluent_bundle::FluentResource::try_new(source.to_owned()) {
        let _ = bundle.add_resource(resource);
    }
    [
        "title",
        "unavailable",
        "search",
        "apply",
        "members",
        "founded",
        "rank",
        "joined",
        "empty",
        "previous",
        "next",
        "forming",
        "active",
        "disbanding",
        "world",
        "all-worlds",
        "back",
    ]
    .iter()
    .map(|key| {
        bundle
            .get_message(key)
            .and_then(|m| m.value())
            .map(|p| bundle.format_pattern(p, None, &mut vec![]).into_owned())
            .unwrap_or_default()
    })
    .collect()
}
fn date(s: &str) -> Result<String, Unavailable> {
    let n = s.parse::<i64>().map_err(|_| Unavailable::Evidence)?;
    let time = time::OffsetDateTime::from_unix_timestamp(n).map_err(|_| Unavailable::Evidence)?;
    Ok(time.date().to_string())
}
fn encoded(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}
const PAGE_SIZE: usize = 50;
const MAX_PAGE: usize = 1_000_000;

async fn load(
    state: &Guilds,
    lang: &str,
    labels: &[String],
    name: Option<&str>,
    picker: &WorldPicker,
    search: &str,
    start: usize,
) -> Result<(Vec<Guild>, bool), Unavailable> {
    if !state.serving_qualified {
        return Err(Unavailable::Evidence);
    }
    let privacy_cut = crate::privacy::Cut::read(&state.db)
        .await
        .map_err(|_| Unavailable::Database)?;
    let wm=sqlx::query("SELECT epoch::text,watermark,payload FROM public_snapshots WHERE family='guild' AND NOT public_projection_conflicted('guild') AND NOT public_projection_conflicted('character_profile') AND subject='v2' AND is_watermark AND epoch=(SELECT highest_epoch FROM public_projection_state WHERE id=1)").fetch_optional(&state.db).await.map_err(|_|Unavailable::Database)?.ok_or(Unavailable::Evidence)?;
    let watermark_payload: serde_json::Value =
        wm.try_get("payload").map_err(|_| Unavailable::Evidence)?;
    if !wire::authority(&state.config.source_authority)
        || watermark_payload["source_authority"].as_str()
            != Some(state.config.source_authority.as_str())
    {
        return Err(Unavailable::Evidence);
    }
    let epoch: String = wm.try_get("epoch").map_err(|_| Unavailable::Evidence)?;
    let through: i64 = wm.try_get("watermark").map_err(|_| Unavailable::Evidence)?;
    let current = i64::try_from(now()).map_err(|_| Unavailable::Evidence)?;
    if through > current.saturating_add(1) || current.saturating_sub(through).saturating_add(1) > 30
    {
        return Err(Unavailable::Evidence);
    }
    let profile_through: Option<i64> = sqlx::query_scalar("SELECT watermark FROM public_snapshots WHERE family='character_profile' AND NOT public_projection_conflicted('character_profile') AND subject='' AND is_watermark AND epoch=(SELECT highest_epoch FROM public_projection_state WHERE id=1)").fetch_optional(&state.db).await.map_err(|_|Unavailable::Database)?;
    let profile_through = profile_through.ok_or(Unavailable::Evidence)?;
    if profile_through > current.saturating_add(1)
        || current.saturating_sub(profile_through).saturating_add(1) > 30
    {
        return Err(Unavailable::Evidence);
    }
    // Select a bounded page of registered-world guilds before reading member
    // profiles. Count duplicate names before slicing so a page boundary cannot
    // hide ambiguous evidence. Count same-world case variants together before
    // matching the exact detail spelling and checking for cross-world ties.
    let (world_ids, world_names): (Vec<_>, Vec<_>) = picker.options().iter().cloned().unzip();
    let mut rows: Vec<(String, serde_json::Value, i64)> = sqlx::query_as(
        r#"WITH scoped AS (
             SELECT s.subject, s.payload, w.name AS world_name,
                    s.payload->'guild'->0->>'name' AS guild_name,
                    count(*) OVER (PARTITION BY w.id,
                        lower((s.payload->'guild'->0->>'name') COLLATE pg_unicode_fast)) AS copies
             FROM public_snapshots s
             JOIN unnest($4::text[], $5::text[]) AS w(id, name)
               ON w.id=s.payload->'guild'->0->>'world_id'
             WHERE s.family='guild' AND NOT s.is_watermark AND s.epoch=$1::numeric
               AND NOT public_projection_conflicted('guild')
               AND ($2::text IS NULL OR
                    lower((s.payload->'guild'->0->>'name') COLLATE pg_unicode_fast) =
                    lower($2 COLLATE pg_unicode_fast))
               AND ($3::text IS NULL OR w.id=$3)
         )
         SELECT subject, payload, copies FROM scoped
         WHERE CASE WHEN $2 IS NOT NULL THEN guild_name=$2
                    ELSE strpos(lower(guild_name COLLATE pg_unicode_fast),
                                lower($6::text COLLATE pg_unicode_fast)) > 0 END
         ORDER BY guild_name COLLATE "C", world_name COLLATE "C", subject
         LIMIT $7 OFFSET $8"#,
    )
    .bind(&epoch)
    .bind(name)
    .bind(picker.selected())
    .bind(&world_ids)
    .bind(&world_names)
    .bind(search)
    .bind(if name.is_some() {
        2
    } else {
        PAGE_SIZE as i64 + 1
    })
    .bind(if name.is_some() { 0 } else { start as i64 })
    .fetch_all(&state.db)
    .await
    .map_err(|_| Unavailable::Database)?;
    if (name.is_some() && rows.len() > 1) || rows.iter().any(|(_, _, copies)| *copies != 1) {
        return Err(Unavailable::Evidence);
    }
    let more = rows.len() > PAGE_SIZE;
    rows.truncate(PAGE_SIZE);
    let selected_subjects: Vec<_> = rows.iter().map(|(subject, _, _)| subject.clone()).collect();
    let mut identities = vec![];
    let mut result = vec![];
    for (subject, payload, _) in rows {
        identities.push(("guild", subject.clone(), payload.clone()));
        if payload["contract_version"] != 2
            || payload["source_authority"].as_str() != Some(state.config.source_authority.as_str())
        {
            return Err(Unavailable::Evidence);
        }
        let guilds: Vec<wire::Guild> =
            serde_json::from_value(payload["guild"].clone()).map_err(|_| Unavailable::Evidence)?;
        if guilds.len() > 1 {
            return Err(Unavailable::Evidence);
        }
        for g in guilds {
            wire::validate(&g, current).map_err(|_| Unavailable::Evidence)?;
            let Some(world) = picker.name(&g.world_id) else {
                continue;
            };
            let mut eligible = Vec::new();
            for member in &g.members {
                let profile =
                    crate::ingest::latest(&state.db, "character_profile", &member.character_id)
                        .await
                        .map_err(|_| Unavailable::Database)?;
                let Some(payload) = profile else {
                    continue;
                };
                identities.push((
                    "character_profile",
                    member.character_id.clone(),
                    payload.clone(),
                ));
                let Some(profiles) = payload["profile"].as_array() else {
                    return Err(Unavailable::Evidence);
                };
                if profiles.is_empty() {
                    continue;
                }
                if profiles.len() != 1 {
                    return Err(Unavailable::Evidence);
                }
                let profile = &profiles[0];
                let memberships = profile["guild"].as_array().ok_or(Unavailable::Evidence)?;
                if profile["world_id"].as_str() == Some(g.world_id.as_str())
                    && profile["name"].as_str() == Some(member.name.as_str())
                    && profile["guild_visible"].as_bool() == Some(true)
                    && memberships.len() == 1
                    && memberships[0]["guild_id"].as_str() == Some(subject.as_str())
                    && memberships[0]["rank_level"].as_u64() == Some(u64::from(member.rank_level))
                {
                    eligible.push(member);
                }
            }
            let refs: Vec<_> = eligible
                .iter()
                .map(|m| MemberRef {
                    character_id: m.character_id.clone(),
                    guild_id: subject.clone(),
                    world_id: g.world_id.clone(),
                    name: m.name.clone(),
                })
                .collect();
            let visible = state.visibility.visible_batch(&epoch, &refs).await?;
            if visible.len() != refs.len() {
                return Err(Unavailable::Evidence);
            }
            let mut members = vec![];
            for (m, allowed) in eligible.into_iter().zip(visible) {
                if allowed {
                    members.push(Member {
                        name: m.name.clone(),
                        rank: g
                            .ranks
                            .iter()
                            .find(|r| r.level == m.rank_level)
                            .ok_or(Unavailable::Evidence)?
                            .name
                            .clone(),
                        joined: date(&m.joined_at)?,
                    });
                }
            }
            let state_label = match g.state.as_str() {
                "FORMING" => 11,
                "ACTIVE" => 12,
                "DISBANDING" => 13,
                _ => return Err(Unavailable::Evidence),
            };
            result.push(Guild {
                href: format!("/{lang}/guilds/{}?world={}", encoded(&g.name), g.world_id),
                world: world.to_owned(),
                name: g.name,
                state: labels[state_label].clone(),
                founded: date(&g.founded_at)?,
                members,
            });
        }
    }
    let mut fence = crate::privacy::read_fence(&state.db)
        .await
        .map_err(|_| Unavailable::Database)?;
    let epoch_now: Option<String> = sqlx::query_scalar(
        "SELECT highest_epoch::text FROM public_projection_state WHERE id=1 FOR SHARE",
    )
    .fetch_one(&mut *fence)
    .await
    .map_err(|_| Unavailable::Database)?;
    if epoch_now.as_deref() != Some(&epoch)
        || i64::try_from(now())
            .map_err(|_| Unavailable::Evidence)?
            .saturating_sub(through.min(profile_through))
            .saturating_add(1)
            > 30
    {
        return Err(Unavailable::Evidence);
    }
    let dependencies: bool = sqlx::query_scalar("SELECT NOT public_projection_conflicted('guild') AND NOT public_projection_conflicted('character_profile') AND EXISTS(SELECT 1 FROM public_snapshots WHERE family='guild' AND is_watermark AND subject='v2' AND epoch=$1::numeric AND watermark >= $2 AND payload->>'source_authority'=$4) AND EXISTS(SELECT 1 FROM public_snapshots WHERE family='character_profile' AND is_watermark AND subject='' AND epoch=$1::numeric AND watermark >= $3)")
        .bind(&epoch).bind(through).bind(profile_through).bind(&state.config.source_authority).fetch_one(&mut *fence).await.map_err(|_| Unavailable::Database)?;
    if !dependencies {
        return Err(Unavailable::Evidence);
    }
    for (family, subject, payload) in identities {
        let current: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM public_snapshots WHERE family=$4 AND NOT public_projection_conflicted($4) AND subject=$1 AND NOT is_watermark AND epoch=$2::numeric AND epoch=(SELECT highest_epoch FROM public_projection_state WHERE id=1) AND payload=$3)").bind(subject).bind(&epoch).bind(payload).bind(family).fetch_one(&mut *fence).await.map_err(|_| Unavailable::Database)?;
        if !current {
            return Err(Unavailable::Evidence);
        }
    }
    // A publisher can introduce a competing subject without changing the epoch
    // or any selected payload. Recheck those names while publication is fenced.
    // Only unscoped details also require exact names to be unique across worlds.
    if !selected_subjects.is_empty() {
        let ambiguous: bool = sqlx::query_scalar(
            r#"WITH guilds AS NOT MATERIALIZED (
                 SELECT subject, payload->'guild'->0->>'world_id' AS world_id,
                        payload->'guild'->0->>'name' AS name
                 FROM public_snapshots
                 WHERE family='guild' AND NOT is_watermark AND epoch=$1::numeric
             )
             SELECT EXISTS (
                 SELECT 1 FROM guilds selected
                 JOIN guilds candidate ON candidate.subject <> selected.subject
                 WHERE selected.subject=ANY($2::text[])
                   AND candidate.world_id=ANY($3::text[])
                   AND ((candidate.world_id=selected.world_id
                         AND lower(candidate.name COLLATE pg_unicode_fast) =
                             lower(selected.name COLLATE pg_unicode_fast))
                        OR ($4 AND candidate.name=selected.name))
             )"#,
        )
        .bind(&epoch)
        .bind(&selected_subjects)
        .bind(&world_ids)
        .bind(name.is_some() && picker.selected().is_none())
        .fetch_one(&mut *fence)
        .await
        .map_err(|_| Unavailable::Database)?;
        if ambiguous {
            return Err(Unavailable::Evidence);
        }
    }
    if !privacy_cut
        .validate(&mut fence)
        .await
        .map_err(|_| Unavailable::Evidence)?
    {
        return Err(Unavailable::Evidence);
    }
    fence.commit().await.map_err(|_| Unavailable::Database)?;
    if now()
        .saturating_sub(
            u64::try_from(through.min(profile_through)).map_err(|_| Unavailable::Evidence)?,
        )
        .saturating_add(1)
        > 30
    {
        return Err(Unavailable::Evidence);
    }
    Ok((result, more))
}
async fn page(
    State(state): State<Guilds>,
    OriginalUri(uri): OriginalUri,
    RawQuery(raw): RawQuery,
    headers: axum::http::HeaderMap,
) -> Response {
    if !state.config.enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    let en = oteryn_ui::browser_language(uri.path(), &headers) == "en";
    let lang = if en { "en" } else { "pl" };
    let labels = labels(en);
    let Ok(query) = serde_urlencoded::from_str::<Query>(raw.as_deref().unwrap_or("")) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let world = query.world.filter(|value| !value.is_empty());
    let search = query.q.unwrap_or_default();
    let index = query.page.unwrap_or(1);
    if search.chars().count() > 80
        || search.chars().any(char::is_control)
        || world
            .as_deref()
            .is_some_and(|id| !crate::world_directories::world_id(id))
        || index == 0
        || index > MAX_PAGE
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let search = search.trim().to_owned();
    let prefix = if uri.path().starts_with("/en/") {
        "/en/guilds"
    } else if uri.path().starts_with("/pl/") {
        "/pl/guilds"
    } else {
        "/guilds"
    };
    let detail = uri.path() != prefix;
    let name = if detail {
        let Some(raw) = uri.path().strip_prefix(&format!("{prefix}/")) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let Ok(name) = percent_encoding::percent_decode_str(raw).decode_utf8() else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        if !wire::name(&name) {
            return StatusCode::BAD_REQUEST.into_response();
        }
        Some(name.into_owned())
    } else {
        None
    };
    let start = (index - 1) * PAGE_SIZE;
    let (picker, result) = match WorldPicker::load(&state.db, world.as_deref()).await {
        Ok(picker) => {
            let result = load(
                &state,
                lang,
                &labels,
                name.as_deref(),
                &picker,
                &search,
                start,
            )
            .await;
            (picker, result)
        }
        Err(StatusCode::NOT_FOUND) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => (WorldPicker::default(), Err(Unavailable::Database)),
    };
    let unavailable = result.is_err();
    let status = if unavailable {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    let (mut guilds, mut more) = result.unwrap_or_default();
    if detail {
        if !unavailable && guilds.is_empty() {
            return StatusCode::NOT_FOUND.into_response();
        }
        for g in &mut guilds {
            more = start + PAGE_SIZE < g.members.len();
            g.members = std::mem::take(&mut g.members)
                .into_iter()
                .skip(start)
                .take(PAGE_SIZE)
                .collect();
        }
    }
    let world_query = picker
        .selected()
        .map_or_else(String::new, |id| format!("&world={id}"));
    let link = |p| {
        format!(
            "{}?q={}&page={p}{world_query}",
            uri.path(),
            encoded(&search)
        )
    };
    let base = format!("/{lang}/guilds");
    let back = picker
        .selected()
        .map_or_else(|| base.clone(), |id| format!("{base}?world={id}"));
    let previous = if index > 1 {
        link(index - 1)
    } else {
        String::new()
    };
    let next = if more && index < MAX_PAGE {
        link(index + 1)
    } else {
        String::new()
    };
    let other = if lang == "en" { "pl" } else { "en" };
    let suffix = name
        .as_deref()
        .map_or_else(String::new, |name| format!("/{}", encoded(name)));
    let alternate = format!(
        "/{other}/guilds{suffix}?q={}&page={index}{world_query}",
        encoded(&search)
    );
    let page = Page {
        lang,
        labels,
        unavailable,
        detail,
        search,
        guilds,
        previous,
        next,
        base,
        back,
        picker,
    };
    match page.render() {
        Ok(html) => (
            status,
            axum::Extension(oteryn_web::chrome::AlternateUrl(alternate)),
            Html(html),
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
