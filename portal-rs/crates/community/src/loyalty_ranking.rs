//! World ranking over Store's published points and currently opted-in representatives.
use super::{Directory, Unavailable, language};
use askama::Template;
use axum::{
    Extension,
    extract::{Path, RawQuery, State},
    http::{StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{MethodRouter, get},
};
use oteryn_web::{
    Language,
    ratelimit::{ClientSource, Keys, NamedPolicy, RateLimiter},
};
use sqlx::{PgConnection, PgPool};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

pub(super) fn route(db: &PgPool) -> MethodRouter<Directory> {
    get(handle).layer(Extension(RateLimiter::new(db.clone())))
}

#[derive(Template)]
#[template(
    ext = "html",
    source = r#"<!doctype html>
<html lang="{{ lang }}" data-theme="dark">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>{{ title }}</title>
  <link rel="stylesheet" href="/static/css/tokens.css">
  <link rel="stylesheet" href="/static/css/components.css">
</head>
<body class="op-theme">
<main id="main" class="op-stack">
  <h1 id="ranking-title">{{ title }} · {{ world }}</h1>
  {% if rows.is_empty() %}
    <p>{{ empty }}</p>
  {% else %}
    <div class="op-table-wrap" role="region" aria-labelledby="ranking-title" tabindex="0">
      <table class="op-table">
        <thead><tr><th scope="col">{{ rank }}</th><th scope="col">{{ name }}</th><th scope="col">{{ points }}</th></tr></thead>
        <tbody>
        {% for (character, score) in rows %}
          <tr><td>{{ loop.index }}</td><th scope="row">{{ character }}</th><td>{{ score }}</td></tr>
        {% endfor %}
        </tbody>
      </table>
    </div>
  {% endif %}
</main>
</body>
</html>"#
)]
struct Page {
    lang: &'static str,
    world: String,
    title: &'static str,
    rank: String,
    name: String,
    points: String,
    empty: &'static str,
    rows: Vec<(String, i32)>,
}

async fn handle(
    State(state): State<Directory>,
    Path((locale, world)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    Extension(selections): Extension<Arc<dyn super::details::Selections>>,
    Extension(limiter): Extension<RateLimiter>,
    ClientSource(ip): ClientSource,
) -> Response {
    let Some(en) = language(&locale) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let lang = if en { Language::En } else { Language::Pl };
    let Ok(world) = Uuid::parse_str(&world) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if query.is_some()
        || world.get_version_num() != 7
        || world.get_variant() != uuid::Variant::RFC4122
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if let Err(denial) = limiter
        .check(NamedPolicy::PublicGameData, &[Keys::source(ip)])
        .await
    {
        return denial.response(lang, false);
    }
    let response = match tokio::time::timeout(
        Duration::from_secs(3),
        load(&state, selections.as_ref(), world),
    )
    .await
    {
        Ok(Ok(Some((world, rows)))) => {
            let page = Page {
                lang: lang.code(),
                title: if en {
                    "Loyalty ranking"
                } else {
                    "Ranking lojalności"
                },
                world,
                rank: lang.text("rankings-rank"),
                name: lang.text("rankings-name"),
                points: super::badge_text(en, "loyalty"),
                empty: if en {
                    "No eligible representatives."
                } else {
                    "Brak uprawnionych reprezentantów."
                },
                rows,
            };
            match page.render() {
                Ok(body) => Html(body).into_response(),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
        Ok(Ok(None)) => StatusCode::NOT_FOUND.into_response(),
        _ => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    (
        [
            (header::CACHE_CONTROL, "no-store, private"),
            (header::CONTENT_LANGUAGE, lang.code()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'self'; base-uri 'none'; frame-ancestors 'none'",
            ),
        ],
        response,
    )
        .into_response()
}

#[derive(sqlx::FromRow, PartialEq, Eq)]
struct Candidate {
    owner: Uuid,
    character: Uuid,
    name: String,
    points: i32,
    selection_version: String,
    ownership_version: String,
}

/// Limit the candidate window before calling the per-account selection reader.
/// Both Store publishers expose absolute points, so take the newest observed
/// score without publishing a snapshot or advancing either revision.
async fn candidates(
    db: &mut PgConnection,
    world: Uuid,
    epoch: &str,
) -> Result<Vec<Candidate>, sqlx::Error> {
    sqlx::query_as(
        "SELECT s.account_id AS owner,c.character_id AS character,c.name,
                score.loyalty_points AS points,s.xmin::text AS selection_version,
                owner_snapshot.xmin::text AS ownership_version
         FROM account_badge_selections s
         JOIN account_characters c ON (c.account_id,c.character_id)=(s.account_id,s.loyalty_id)
         JOIN accounts a ON a.id=s.account_id AND a.status='active' AND a.email_verified_at IS NOT NULL
         JOIN character_profiles p ON (p.account_id,p.character_id)=(c.account_id,c.character_id)
         JOIN account_character_snapshots owner_snapshot ON owner_snapshot.account_id=c.account_id
             AND NOT owner_snapshot.invalid
         JOIN account_character_feed f ON f.id=1 AND f.highest_epoch=f.watermark_epoch
             AND f.highest_epoch=owner_snapshot.projection_epoch AND f.source_authority=owner_snapshot.source_authority
             AND f.complete_through BETWEEN floor(extract(epoch FROM statement_timestamp()))::bigint-29
                                       AND floor(extract(epoch FROM statement_timestamp()))::bigint+1
         JOIN public_snapshots profile ON profile.family='character_profile'
             AND profile.subject=c.character_id::text AND NOT profile.is_watermark
             AND profile.epoch=$2::numeric AND jsonb_array_length(profile.payload->'profile')=1
             AND profile.payload->'profile'->0->>'world_id'=c.world_id::text
             AND profile.payload->'profile'->0->>'name'=c.name
         JOIN public_snapshots w ON w.family=profile.family AND w.epoch=profile.epoch
             AND w.subject='' AND w.is_watermark AND profile.watermark<=w.watermark
         JOIN LATERAL (
             SELECT loyalty_points FROM (
                 SELECT loyalty_points,computed_at AS observed,false AS stream
                 FROM loyalty_state WHERE account_id=s.account_id
                 UNION ALL
                 SELECT loyalty_points,updated_at,true
                 FROM loyalty_stream_state WHERE account_id=s.account_id
             ) scores ORDER BY observed DESC,stream DESC LIMIT 1
         ) score ON true
         WHERE c.world_id=$1 AND c.availability='AVAILABLE'
           AND NOT (p.hidden OR a.character_profiles_hidden)
         ORDER BY score.loyalty_points DESC,c.character_id,s.account_id
         LIMIT 100",
    )
    .bind(world)
    .bind(epoch)
    .fetch_all(db)
    .await
}

async fn projection_cut(db: &mut PgConnection) -> Result<(String, i64), sqlx::Error> {
    sqlx::query_as(
        "SELECT p.highest_epoch::text,w.watermark FROM public_projection_state p
         JOIN public_snapshots w ON w.epoch=p.highest_epoch
             AND w.family='character_profile' AND w.subject='' AND w.is_watermark
         WHERE p.id=1 AND NOT public_projection_conflicted(w.family)
           AND w.watermark BETWEEN floor(extract(epoch FROM statement_timestamp()))::bigint-29
                               AND floor(extract(epoch FROM statement_timestamp()))::bigint+1
         FOR SHARE OF p",
    )
    .fetch_one(db)
    .await
}

type Ranking = (String, Vec<(String, i32)>);

async fn load(
    state: &Directory,
    selections: &dyn super::details::Selections,
    world: Uuid,
) -> Result<Option<Ranking>, Unavailable> {
    let cut = crate::privacy::Cut::read(&state.db).await?;
    let mut initial = crate::privacy::read_fence(&state.db).await?;
    let name: Option<String> = sqlx::query_scalar("SELECT name FROM world_status WHERE id=$1")
        .bind(world)
        .fetch_optional(&mut *initial)
        .await?;
    let Some(name) = name else {
        return Ok(None);
    };
    let (current_epoch, _) = projection_cut(&mut initial).await?;
    let before = candidates(&mut initial, world, &current_epoch).await?;
    initial.commit().await?;
    if before.is_empty() {
        state.privacy.visible("").await?;
    }

    let mut rows = Vec::new();
    for candidate in &before {
        if super::valid_name(&candidate.name)
            && selections.loyalty_character(candidate.owner).await == Some(candidate.character)
            && state
                .privacy
                .visible(&candidate.character.to_string())
                .await?
        {
            rows.push((candidate.name.clone(), candidate.points));
        }
    }

    let mut final_cut = crate::privacy::read_fence(&state.db).await?;
    let (final_epoch, through) = projection_cut(&mut final_cut).await?;
    if final_epoch != current_epoch
        || !cut.validate(&mut final_cut).await?
        || candidates(&mut final_cut, world, &current_epoch).await? != before
    {
        return Err(Unavailable);
    }
    final_cut.commit().await?;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    if !(now.saturating_sub(29)..=now.saturating_add(1)).contains(&through) {
        return Err(Unavailable);
    }
    Ok(Some((name, rows)))
}
