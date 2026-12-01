//! Explicitly published, time bounded editorial announcements.
use crate::revisions::{self, Edit, Target};
use oteryn_admin::{
    audit::{self, AuditContext, Entry},
    rbac::{AccountStateReader, Authorizer, CheckContext, Permission},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid announcement")]
    Invalid,
    #[error("announcement conflict")]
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
enum Change {
    Create {
        submission_id: Uuid,
        input: Input,
    },
    Existing {
        id: Uuid,
        edit: Edit<(Input, i64), i64>,
    },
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
    /// Each create form has its own submission ID, scoped to the authorized actor.
    pub async fn create<A: AccountStateReader>(
        &self,
        auth: &Authorizer<A>,
        context: CheckContext,
        submission_id: Uuid,
        input: Input,
    ) -> Result<Uuid, Error> {
        if submission_id.is_nil() {
            return Err(Error::Invalid);
        }
        self.save_change(
            auth,
            context,
            Change::Create {
                submission_id,
                input,
            },
        )
        .await
    }

    /// An edit uses an optimistic version and records the staff action atomically.
    pub async fn save<A: AccountStateReader>(
        &self,
        auth: &Authorizer<A>,
        context: CheckContext,
        (id, version): (Uuid, i64),
        input: Input,
    ) -> Result<Uuid, Error> {
        self.save_change(
            auth,
            context,
            Change::Existing {
                id,
                edit: Edit::Save((input, version)),
            },
        )
        .await
    }

    async fn save_change<A: AccountStateReader>(
        &self,
        auth: &Authorizer<A>,
        context: CheckContext,
        change: Change,
    ) -> Result<Uuid, Error> {
        let existing = match &change {
            Change::Create { .. } => None,
            Change::Existing { id, .. } => Some(*id),
        };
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
        let (id, input, version, restored_from, submission) = match change {
            Change::Create {
                submission_id,
                input,
            } => {
                input.validate()?;
                // Persist the original payload's digest so edits and restores cannot change
                // which payload may be replayed. Keep the serialized fields stable across releases.
                let payload = serde_json::to_vec(&input).map_err(|_| Error::Invalid)?;
                let digest = Sha256::digest(payload).to_vec();
                // The authorization lock protocol serializes this lookup and the insert.
                let receipt: Option<(Uuid, Vec<u8>)> = sqlx::query_as(
                    "SELECT announcement_id, input_digest FROM announcement_submissions
                     WHERE actor_id=$1 AND submission_id=$2",
                )
                .bind(context.account)
                .bind(submission_id)
                .fetch_optional(&mut *tx)
                .await?;
                if let Some((id, stored_digest)) = receipt {
                    if stored_digest != digest {
                        return Err(Error::Conflict);
                    }
                    crate::revalidate(auth, &mut tx, context, &permissions).await?;
                    tx.commit().await?;
                    return Ok(id);
                }
                (
                    Uuid::now_v7(),
                    input,
                    0,
                    None,
                    Some((submission_id, digest)),
                )
            }
            Change::Existing {
                id,
                edit: Edit::Save((input, version)),
            } => {
                input.validate()?;
                (id, input, version, None, None)
            }
            Change::Existing {
                id,
                edit: Edit::Restore { source, form },
            } => {
                if form.expected_revision < 1 {
                    return Err(revisions::Error::Invalid.into());
                }
                let snapshot = Target::Announcement(id).snapshot(&mut tx, source).await?;
                let input = Input::draft_from(&snapshot)?;
                input.validate()?;
                (id, input, form.expected_revision, Some(source), None)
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
        if let Some((submission_id, digest)) = submission {
            sqlx::query(
                "INSERT INTO announcement_submissions (actor_id, submission_id, announcement_id, input_digest)
                 VALUES ($1,$2,$3,$4)",
            )
            .bind(context.account)
            .bind(submission_id)
            .bind(id)
            .bind(digest)
            .execute(&mut *tx)
            .await?;
        }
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
    let lang = if path.starts_with("/en/")
        || request
            .uri()
            .query()
            .is_some_and(|q| q.split('&').any(|p| p == "lang=en"))
    {
        "en"
    } else {
        "pl"
    };
    let mut response = next.run(request).await;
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
    // Fragments and non-page responses are left intact.
    if let Some(position) = html.find("<main") {
        let ticker = crate::today::render_ticker(&pool, lang, OffsetDateTime::now_utc()).await;
        html.insert_str(position, &ticker);
        parts.headers.remove(header::CONTENT_LENGTH);
        parts.headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store, max-age=0"),
        );
    }
    response = axum::response::Response::from_parts(parts, Body::from(html));
    response
}

#[path = "announcements_staff.rs"]
mod staff;
pub use staff::{admin_router, configured_router, staff_router};
