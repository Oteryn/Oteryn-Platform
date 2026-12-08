//! SSR boundary. Browser sessions and CSRF are provided by the web crate.
use super::*;
use askama::Template;
use axum::{
    http::{StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
};
use fluent_bundle::{FluentBundle, FluentResource};

type AchievementOption = (String, String, bool);

#[derive(Template)]
#[template(path = "badges/selection.html", config = "src/badges/askama.toml")]
struct Page {
    lang: String,
    csrf: String,
    title: String,
    introduction: String,
    badges_label: String,
    achievements_label: String,
    profile_label: String,
    loyalty_label: String,
    none: String,
    save: String,
    achievement_status: String,
    last_update: String,
    achievements_enabled: bool,
    editable: bool,
    read_only_status: String,
    version: i64,
    badges: Vec<(String, String, String, bool, bool)>,
    characters: Vec<(String, String, bool, bool)>,
    slots: Vec<(usize, Vec<AchievementOption>)>,
}
fn text(lang: &str, key: &str) -> String {
    let source = if lang == "en" {
        include_str!("../../../../templates/badges/en.ftl")
    } else {
        include_str!("../../../../templates/badges/pl.ftl")
    };
    let Ok(locale) = lang.parse() else {
        return String::new();
    };
    let mut bundle = FluentBundle::new(vec![locale]);
    if let Ok(resource) = FluentResource::try_new(source.into()) {
        let _ = bundle.add_resource(resource);
    }
    bundle
        .get_message(key)
        .and_then(|m| m.value())
        .map(|p| bundle.format_pattern(p, None, &mut vec![]).into_owned())
        .unwrap_or_default()
}
fn last_complete(lang: &str, last_updated_at: Option<i64>) -> String {
    match last_updated_at {
        Some(seconds) => format!("{} {seconds}", text(lang, "last-complete")),
        None => text(lang, "no-success"),
    }
}

fn status(error: Error) -> Response {
    match error {
        Error::Disabled => StatusCode::NOT_FOUND,
        Error::Invalid => StatusCode::UNPROCESSABLE_ENTITY,
        Error::Denied => StatusCode::FORBIDDEN,
        Error::Conflict => StatusCode::CONFLICT,
        Error::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
    }
    .into_response()
}
fn private(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("x-robots-tag"),
        header::HeaderValue::from_static("noindex, nofollow"),
    );
    response
}
fn authorize(enabled: bool, account: Option<Uuid>, lang: &str) -> Result<Uuid, Box<Response>> {
    if !enabled {
        return Err(Box::new(status(Error::Disabled)));
    }
    if !["en", "pl"].contains(&lang) {
        return Err(Box::new(StatusCode::BAD_REQUEST.into_response()));
    }
    account.ok_or_else(|| Box::new(Redirect::to(&format!("/{lang}/login")).into_response()))
}
pub fn configured(pool: PgPool) -> Service<LocalEvidence> {
    Service {
        pool,
        enabled: std::env::var("OTERYN_ACCOUNT_BADGES_ENABLED").as_deref() == Ok("true"),
        evidence: LocalEvidence::configured(),
    }
}
pub async fn show<E: Evidence>(
    service: &Service<E>,
    account: Option<Uuid>,
    lang: &str,
    csrf: Result<String, sqlx::Error>,
) -> Response {
    private(show_inner(service, account, lang, csrf).await)
}
async fn show_inner<E: Evidence>(
    service: &Service<E>,
    account: Option<Uuid>,
    lang: &str,
    csrf: Result<String, sqlx::Error>,
) -> Response {
    let account = match authorize(service.enabled, account, lang) {
        Ok(a) => a,
        Err(r) => return *r,
    };
    let csrf = match csrf {
        Ok(v) => v,
        Err(_) => return status(Error::Unavailable),
    };
    let view = match service.owner(account).await {
        Ok(v) => v,
        Err(e) => return status(e),
    };
    let t = |key| text(lang, key);
    let badges = BADGE_KEYS
        .into_iter()
        .map(|key| {
            let selected = view.selection.badges.iter().any(|k| k == key);
            if key == PREMIUM_BADGE {
                let active = view.facts.premium_active();
                let status = match active {
                    Some(true) => "premium-active",
                    Some(false) => "premium-inactive",
                    None => "unavailable",
                };
                return (
                    key.into(),
                    t(key),
                    t(status),
                    selected,
                    !selected && active != Some(true),
                );
            }
            let value = view.facts.badge_value(key).map(|value| value.to_string());
            (
                key.into(),
                t(key),
                value.clone().unwrap_or_else(|| t("unavailable")),
                selected,
                value.is_none(),
            )
        })
        .collect();
    let characters = view
        .facts
        .characters
        .iter()
        .filter(|c| c.public && !c.ownership.is_empty())
        .map(|c| {
            (
                c.id.to_string(),
                c.name.clone(),
                view.selection.profile == Some(c.id),
                view.selection.loyalty == Some(c.id),
            )
        })
        .collect();
    let mut slots = Vec::new();
    let mut last_update = String::new();
    let achievement_status = match &view.achievements {
        Some(FeedView::Complete { earned, .. }) => {
            let eligible: Vec<_> = earned.iter().filter(|row| row.featureable).collect();
            let selected: Vec<_> = view
                .selection
                .achievements
                .iter()
                .map(String::as_str)
                .filter(|id| eligible.iter().any(|row| row.achievement_id == *id))
                .collect();
            if eligible.is_empty() {
                t("no-featureable")
            } else {
                for index in 0..5 {
                    let options = eligible
                        .iter()
                        .map(|row| {
                            (
                                row.achievement_id.clone(),
                                row.name.clone(),
                                selected
                                    .get(index)
                                    .is_some_and(|id| *id == row.achievement_id),
                            )
                        })
                        .collect();
                    slots.push((index + 1, options));
                }
                String::new()
            }
        }
        Some(
            FeedView::Partial {
                last_updated_at, ..
            }
            | FeedView::Unavailable { last_updated_at },
        ) => {
            last_update = last_complete(lang, *last_updated_at);
            t("unavailable")
        }
        // Without a feed or a character to feature, there is no choice to make.
        None if service.evidence.achievement_feed().is_some()
            && view
                .facts
                .characters
                .iter()
                .any(|c| c.public && !c.ownership.is_empty()) =>
        {
            t("choose-profile")
        }
        None => t("unavailable"),
    };
    let page = Page {
        lang: lang.into(),
        csrf,
        title: t("title"),
        introduction: t("introduction"),
        badges_label: t("badges"),
        achievements_label: t("achievements"),
        profile_label: t("profile"),
        loyalty_label: t("ranking"),
        none: t("none"),
        save: t("save"),
        achievement_status,
        last_update,
        achievements_enabled: service.evidence.achievement_feed().is_some()
            || !view.selection.achievements.is_empty(),
        editable: view.editable,
        read_only_status: t("read-only"),
        version: view.version,
        badges,
        characters,
        slots,
    };
    match page.render() {
        Ok(html) => Html(html).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
fn parse(fields: Vec<(String, String)>) -> Result<(Selection, Option<i64>), Error> {
    if fields.len() > 14 {
        return Err(Error::Invalid);
    }
    let mut selection = Selection::default();
    let mut version = None;
    let mut singular = BTreeSet::new();
    for (key, value) in fields {
        match key.as_str() {
            "badge" => selection.badges.push(value),
            "achievement" => {
                if !value.is_empty() {
                    selection.achievements.push(value);
                }
            }
            "version" => {
                let parsed = value.parse::<i64>().map_err(|_| Error::Invalid)?;
                if version.is_some() || parsed < 0 || parsed.to_string() != value {
                    return Err(Error::Invalid);
                }
                version = Some(parsed);
            }
            "profile" | "ranking" | "_csrf" => {
                if !singular.insert(key.clone()) {
                    return Err(Error::Invalid);
                }
                if key == "_csrf" {
                    continue;
                }
                let id = if value.is_empty() {
                    None
                } else {
                    let id = Uuid::parse_str(&value).map_err(|_| Error::Invalid)?;
                    if !valid_id(id) || id.to_string() != value {
                        return Err(Error::Invalid);
                    }
                    Some(id)
                };
                if key == "profile" {
                    selection.profile = id;
                } else {
                    selection.loyalty = id;
                }
            }
            _ => return Err(Error::Invalid),
        }
    }
    Ok((selection, version))
}
/// Mounted exclusively inside authenticated session/CSRF middleware.
pub async fn save<E: Evidence>(
    service: &Service<E>,
    account: Option<Uuid>,
    lang: &str,
    fields: Vec<(String, String)>,
    live_in: impl for<'a> FnOnce(&'a mut PgConnection) -> SessionCheck<'a> + Send,
) -> Response {
    private(save_inner(service, account, lang, fields, live_in).await)
}
async fn save_inner<E: Evidence>(
    service: &Service<E>,
    account: Option<Uuid>,
    lang: &str,
    fields: Vec<(String, String)>,
    live_in: impl for<'a> FnOnce(&'a mut PgConnection) -> SessionCheck<'a> + Send,
) -> Response {
    let account = match authorize(service.enabled, account, lang) {
        Ok(a) => a,
        Err(r) => return *r,
    };
    let (selection, version) = match parse(fields) {
        Ok(s) => s,
        Err(e) => return status(e),
    };
    let result = match version {
        Some(version) => {
            service
                .save_versioned(account, &selection, version, live_in)
                .await
        }
        None if service.evidence.achievement_feed().is_some() => Err(Error::Conflict),
        None => service.save(account, &selection, live_in).await,
    };
    match result {
        Ok(()) => Redirect::to(&format!("/{lang}/account/badges")).into_response(),
        Err(Error::Conflict) => (StatusCode::CONFLICT, text(lang, "stale-edit")).into_response(),
        Err(e) => status(e),
    }
}
#[derive(Template)]
#[template(path = "badges/featured.html", config = "src/badges/askama.toml")]
struct FeaturedSection {
    title: String,
    unavailable: Option<(String, String)>,
    names: Vec<String>,
}

/// Render the public section only after the profile's privacy checks pass.
pub fn render_featured(
    lang: &str,
    featured: Option<&FeaturedAchievements>,
) -> Result<String, askama::Error> {
    let (names, unavailable) = match featured {
        Some(FeaturedAchievements::Names(names)) if !names.is_empty() => (names.clone(), None),
        Some(FeaturedAchievements::Unavailable { last_updated_at }) => (
            Vec::new(),
            Some((
                text(lang, "unavailable"),
                last_complete(lang, *last_updated_at),
            )),
        ),
        _ => return Ok(String::new()),
    };
    FeaturedSection {
        title: text(lang, "featured"),
        names,
        unavailable,
    }
    .render()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bad_forms_and_translations() {
        assert_eq!(
            parse(vec![("account_id".into(), Uuid::now_v7().to_string())]),
            Err(Error::Invalid)
        );
        assert_eq!(
            parse(vec![("profile".into(), "bad".into())]),
            Err(Error::Invalid)
        );
        assert_eq!(
            parse(vec![
                ("profile".into(), "".into()),
                ("profile".into(), "".into())
            ]),
            Err(Error::Invalid)
        );
        for value in ["-1", "01", "+1", "9223372036854775808"] {
            assert_eq!(
                parse(vec![("version".into(), value.into())]),
                Err(Error::Invalid)
            );
        }
        assert_eq!(
            parse(vec![("version".into(), "0".into()); 2]),
            Err(Error::Invalid)
        );
        for lang in ["en", "pl"] {
            for key in [
                "title",
                "account-age",
                "loyalty",
                "total-levels",
                "all-professions",
                "unavailable",
                "introduction",
                "featured",
                "no-success",
                "stale-edit",
            ] {
                assert!(!text(lang, key).is_empty());
            }
        }
    }
}
