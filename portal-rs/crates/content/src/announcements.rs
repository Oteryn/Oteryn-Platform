//! Explicitly published, time bounded editorial announcements.
use crate::revisions::{self, Edit, Target};
use oteryn_admin::{
    audit::{self, AuditContext, Entry},
    create_receipt::{self, Receipt},
    rbac::{AccountStateReader, Authorizer, CheckContext, Permission},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid announcement")]
    Invalid,
    #[error("announcement version conflict")]
    Conflict,
    #[error(transparent)]
    Revision(#[from] revisions::Error),
    #[error(transparent)]
    Authorization(#[from] oteryn_admin::rbac::Error),
    #[error(transparent)]
    Storage(#[from] sqlx::Error),
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub publication_state: String,
    pub severity: String,
    pub starts_at: OffsetDateTime,
    pub ends_at: Option<OffsetDateTime>,
    pub title: String,
    pub body: String,
    pub action_label: Option<String>,
    pub action_url: Option<String>,
    pub title_pl: Option<String>,
    pub body_pl: Option<String>,
    pub action_label_pl: Option<String>,
    pub translation_published_at: Option<OffsetDateTime>,
}
fn bounded(s: &str, max: usize) -> bool {
    !s.trim().is_empty() && s.chars().count() <= max
}
/// Only unambiguous first-party paths can become public actions.
pub fn safe_action(s: &str) -> bool {
    s.starts_with('/')
        && !s.starts_with("//")
        && s.len() <= 2048
        && s.bytes().all(|b| {
            b.is_ascii_graphic()
                && !matches!(b, b'\\' | b'<' | b'>' | b'"' | b'\'' | b'%' | b'?' | b'#')
        })
}
fn parse_stamp(value: &str) -> Result<OffsetDateTime, Error> {
    OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .map_err(|_| Error::Invalid)
}

impl Input {
    fn draft_from(snapshot: &serde_json::Value) -> Result<Self, Error> {
        let value = |field| revisions::value(snapshot, field);
        let optional = |field| snapshot[field].as_str().map(str::to_owned);
        Ok(Self {
            publication_state: "draft".into(),
            severity: value("severity"),
            starts_at: parse_stamp(&value("starts_at"))?,
            ends_at: snapshot["ends_at"].as_str().map(parse_stamp).transpose()?,
            title: value("title"),
            body: value("body"),
            action_label: optional("action_label"),
            action_url: optional("action_url"),
            title_pl: optional("title_pl"),
            body_pl: optional("body_pl"),
            action_label_pl: optional("action_label_pl"),
            translation_published_at: None,
        })
    }

    pub fn validate(&self) -> Result<(), Error> {
        let action = match (&self.action_label, &self.action_url) {
            (None, None) => true,
            (Some(label), Some(url)) => bounded(label, 100) && safe_action(url),
            _ => false,
        };
        let translated = self.title_pl.as_deref().is_some_and(|s| bounded(s, 200))
            && self.body_pl.as_deref().is_some_and(|s| bounded(s, 10000))
            && (self.action_url.is_none()
                || self
                    .action_label_pl
                    .as_deref()
                    .is_some_and(|s| bounded(s, 100)));
        if !matches!(self.publication_state.as_str(), "draft" | "published")
            || !matches!(self.severity.as_str(), "info" | "maintenance" | "warning")
            || self.ends_at.is_some_and(|end| end <= self.starts_at)
            || !bounded(&self.title, 200)
            || !bounded(&self.body, 10000)
            || !action
            || self.title_pl.as_deref().is_some_and(|s| !bounded(s, 200))
            || self.body_pl.as_deref().is_some_and(|s| !bounded(s, 10000))
            || self
                .action_label_pl
                .as_deref()
                .is_some_and(|s| !bounded(s, 100))
            || (self.translation_published_at.is_some() && !translated)
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Announcement {
    pub id: Uuid,
    pub title: String,
    pub body: String,
    pub severity: String,
    pub action_label: Option<String>,
    pub action_url: Option<String>,
}
#[derive(Debug, Clone)]
pub struct Announcements {
    pool: PgPool,
}
impl Announcements {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
    pub async fn active(
        &self,
        lang: &str,
        at: OffsetDateTime,
        limit: i64,
    ) -> Result<Vec<Announcement>, Error> {
        if !matches!(lang, "pl" | "en") || !(1..=10).contains(&limit) {
            return Err(Error::Invalid);
        }
        Ok(sqlx::query_as("SELECT id,CASE WHEN $1='pl' THEN title_pl ELSE title END AS title,CASE WHEN $1='pl' THEN body_pl ELSE body END AS body,severity,CASE WHEN $1='pl' THEN action_label_pl ELSE action_label END AS action_label,action_url FROM announcements WHERE publication_state='published' AND severity IN ('info','maintenance','warning') AND starts_at <= $2 AND (ends_at IS NULL OR ends_at > $2) AND ($1='en' OR (translation_published_at <= $2 AND translation_source_updated_at >= updated_at AND length(trim(title_pl))>0 AND length(trim(body_pl))>0 AND (action_url IS NULL OR length(trim(action_label_pl))>0))) ORDER BY severity DESC,starts_at DESC,id DESC LIMIT $3").bind(lang).bind(at).bind(limit).fetch_all(&self.pool).await?)
    }
    /// An edit uses an optimistic version and records the staff action atomically.
    pub async fn save<A: AccountStateReader>(
        &self,
        auth: &Authorizer<A>,
        context: CheckContext,
        existing: Option<(Uuid, i64)>,
        input: Input,
    ) -> Result<Uuid, Error> {
        self.save_with_key(auth, context, existing, input, None)
            .await
    }

    pub(crate) async fn save_with_key<A: AccountStateReader>(
        &self,
        auth: &Authorizer<A>,
        context: CheckContext,
        existing: Option<(Uuid, i64)>,
        input: Input,
        request_key: Option<Uuid>,
    ) -> Result<Uuid, Error> {
        self.save_change(
            auth,
            context,
            existing.map(|(id, _)| id),
            Edit::Save((input, existing.map_or(0, |(_, version)| version))),
            request_key,
        )
        .await
    }

    async fn save_change<A: AccountStateReader>(
        &self,
        auth: &Authorizer<A>,
        context: CheckContext,
        existing: Option<Uuid>,
        change: Edit<(Input, i64), i64>,
        request_key: Option<Uuid>,
    ) -> Result<Uuid, Error> {
        let permissions = [Permission::Access, Permission::ManagePortalAnnouncements];
        let mut tx = self.pool.begin().await?;
        oteryn_admin::rbac::authorize_mutation_with_resources(
            &mut tx,
            &[context.account],
            move |connection| {
                Box::pin(async move {
                    if let Some(id) = existing {
                        sqlx::query("SELECT id FROM announcements WHERE id=$1 FOR UPDATE")
                            .bind(id)
                            .execute(connection)
                            .await?;
                    }
                    Ok(())
                })
            },
            auth,
            context,
            &permissions,
        )
        .await?;
        auth.check_in(&mut tx, context, Permission::Access).await?;
        auth.check_in(&mut tx, context, Permission::ManagePortalAnnouncements)
            .await?;

        let (input, version, restored_from) = match change {
            Edit::Save((input, version)) => (input, version, None),
            Edit::Restore { source, form } => {
                if form.expected_revision < 1 {
                    return Err(revisions::Error::Invalid.into());
                }
                let id = existing.ok_or(Error::Invalid)?;
                let snapshot = Target::Announcement(id).snapshot(&mut tx, source).await?;
                (
                    Input::draft_from(&snapshot)?,
                    form.expected_revision,
                    Some(source),
                )
            }
        };
        input.validate()?;
        let id = if let Some(id) = existing {
            id
        } else {
            match create_receipt::reserve(
                &mut tx,
                "announcement",
                context.account,
                request_key,
                json!(&input),
            )
            .await
            .map_err(|error| match error {
                create_receipt::Error::Invalid => Error::Invalid,
                create_receipt::Error::Conflict => Error::Conflict,
                create_receipt::Error::Storage(error) => error.into(),
            })? {
                Receipt::Fresh(id) => id,
                Receipt::Replay(id) => {
                    crate::revalidate(auth, &mut tx, context, &permissions).await?;
                    tx.commit().await?;
                    return Ok(id);
                }
            }
        };
        let target = Target::Announcement(id);
        let (before, same_publication, previous_source) = if existing.is_some() {
            type StoredVersion = (i64, String, bool, Option<OffsetDateTime>);
            let current: Option<StoredVersion> = sqlx::query_as(
                "SELECT lock_version,publication_state,translation_published_at IS NOT DISTINCT FROM $2::timestamptz,translation_source_updated_at FROM announcements WHERE id=$1 FOR UPDATE",
            )
            .bind(id)
            .bind(input.translation_published_at)
            .fetch_optional(&mut *tx)
            .await?;
            let Some((actual, state, publication, source)) = current else {
                return Err(Error::Conflict);
            };
            if actual != version || version < 1 || !matches!(state.as_str(), "draft" | "published")
            {
                return Err(Error::Conflict);
            }
            (json!({"version":actual,"state":state}), publication, source)
        } else {
            (json!(null), false, None)
        };
        let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut *tx)
            .await?;
        // An unchanged publication stamp cannot reapprove a stale translation.
        let source = input.translation_published_at.and_then(|_| {
            if existing.is_none() || !same_publication {
                Some(now)
            } else {
                previous_source
            }
        });
        sqlx::query("INSERT INTO announcements (id,publication_state,severity,starts_at,ends_at,title,body,action_label,action_url,title_pl,body_pl,action_label_pl,translation_published_at,translation_source_updated_at,created_by,updated_by,updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$16,$15,$15,$14) ON CONFLICT (id) DO UPDATE SET publication_state=$2,severity=$3,starts_at=$4,ends_at=$5,title=$6,body=$7,action_label=$8,action_url=$9,title_pl=$10,body_pl=$11,action_label_pl=$12,translation_published_at=$13,translation_source_updated_at=$16,updated_by=$15,updated_at=CASE WHEN (announcements.title,announcements.body,announcements.action_label,announcements.action_url) IS DISTINCT FROM ($6,$7,$8,$9) THEN $14 ELSE announcements.updated_at END,lock_version=announcements.lock_version+1")
            .bind(id).bind(&input.publication_state).bind(&input.severity).bind(input.starts_at).bind(input.ends_at).bind(&input.title).bind(&input.body).bind(&input.action_label).bind(&input.action_url).bind(&input.title_pl).bind(&input.body_pl).bind(&input.action_label_pl).bind(input.translation_published_at).bind(now).bind(context.account).bind(source).execute(&mut *tx).await?;
        target
            .append(&mut tx, context.account, restored_from)
            .await?;
        let mut after = json!({"state":input.publication_state});
        if let Some(source) = restored_from {
            after["restored_from"] = json!(source);
        }
        audit::append(
            &mut tx,
            Entry {
                context: AuditContext {
                    actor: Some(context.account),
                    request_id: Uuid::now_v7(),
                },
                action: if restored_from.is_some() {
                    "portal.announcement_restored"
                } else {
                    "portal.announcement_saved"
                },
                target: &id.to_string(),
                before,
                after,
            },
        )
        .await?;
        crate::revalidate(auth, &mut tx, context, &permissions).await?;
        tx.commit().await?;
        Ok(id)
    }
}
#[cfg(test)]
#[path = "announcements_tests.rs"]
mod tests;

/// Installs the editorial banner on public HTML responses only.
pub async fn banner(
    axum::extract::State(pool): axum::extract::State<PgPool>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::{
        body::Body,
        http::{HeaderValue, Method, header},
    };
    let path = request.uri().path();
    let eligible = request.method() == Method::GET
        && ![
            "/admin",
            "/account",
            "/api",
            "/internal",
            "/oauth",
            "/static",
        ]
        .iter()
        .any(|p| path.starts_with(p));
    let fallback = oteryn_web::document_language(request.uri(), request.headers()).code();
    let response = next.run(request).await;
    if !eligible
        || response.headers().contains_key(header::CONTENT_ENCODING)
        || !response.status().is_success()
        || !response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v.as_bytes().starts_with(b"text/html"))
    {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = match oteryn_web::decoration::buffer(body, 2 * 1024 * 1024, None).await {
        Ok(bytes) => bytes,
        Err(body) => return axum::response::Response::from_parts(parts, body),
    };
    let Ok(mut html) = String::from_utf8(bytes.to_vec()) else {
        return axum::response::Response::from_parts(parts, Body::from(bytes));
    };
    // The homepage mast overlaps the hero. Its ticker belongs below the hero.
    const HOME_TICKER_SLOT: &str = "<!-- portal-announcement-ticker -->";
    let placement = html
        .find(HOME_TICKER_SLOT)
        .map(|start| start..start + HOME_TICKER_SLOT.len())
        .or_else(|| html.find("<main").map(|start| start..start));
    // Fragments and non-page responses are left intact.
    if let Some(placement) = placement {
        let lang = match parts
            .headers
            .get(header::CONTENT_LANGUAGE)
            .map(HeaderValue::as_bytes)
        {
            Some(b"en") => "en",
            Some(b"pl") => "pl",
            _ => fallback,
        };
        let ticker = crate::today::render_ticker(&pool, lang, OffsetDateTime::now_utc()).await;
        html.replace_range(placement, &ticker);
        parts.headers.remove(header::CONTENT_LENGTH);
        parts.headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store, max-age=0"),
        );
    }
    axum::response::Response::from_parts(parts, Body::from(html))
}

/// Pages where switching the staff language should keep the current editor.
pub(crate) fn editor_path(path: &str) -> Option<String> {
    let tail = path.strip_prefix("/admin/announcements")?;
    (matches!(tail, "" | "/create") || tail.ends_with("/edit")).then(|| path.to_owned())
}

#[path = "announcements_staff.rs"]
mod staff;
pub use staff::{admin_router, configured_router, staff_router};
