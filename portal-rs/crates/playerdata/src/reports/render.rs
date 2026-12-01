use super::{Error, Report, Result, Week};
use askama::Template;
use fluent_bundle::{FluentBundle, FluentResource};

#[derive(Debug, Clone, Copy)]
pub enum Locale {
    Pl,
    En,
}
impl Locale {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "pl" => Ok(Self::Pl),
            "en" => Ok(Self::En),
            _ => Err(Error::Invalid),
        }
    }
    pub fn code(self) -> &'static str {
        match self {
            Self::Pl => "pl",
            Self::En => "en",
        }
    }
}
pub fn message(locale: Locale, key: &str) -> Result<String> {
    let source = match locale {
        Locale::Pl => include_str!("../reports_pl.ftl"),
        Locale::En => include_str!("../reports_en.ftl"),
    };
    let resource = FluentResource::try_new(source.into()).map_err(|_| Error::Unavailable)?;
    let mut bundle =
        FluentBundle::new(vec![locale.code().parse().map_err(|_| Error::Unavailable)?]);
    bundle
        .add_resource(resource)
        .map_err(|_| Error::Unavailable)?;
    let pattern = bundle
        .get_message(key)
        .and_then(|m| m.value())
        .ok_or(Error::Unavailable)?;
    let mut errors = Vec::new();
    let text = bundle
        .format_pattern(pattern, None, &mut errors)
        .into_owned();
    if !errors.is_empty() {
        return Err(Error::Unavailable);
    }
    Ok(text)
}
pub(super) struct EmailPanel<'a> {
    title: String,
    status: String,
    delivery: Option<String>,
    show_news: bool,
    news_label: String,
    subscribed: bool,
    can_enable: bool,
    csrf: &'a str,
    week: i64,
    optin: String,
    preferences: String,
    optout: String,
}

pub(super) fn email_panel(
    locale: Locale,
    csrf: &str,
    week: i64,
    weekly_email: bool,
    state: super::EmailStatus,
) -> Result<Option<EmailPanel<'_>>> {
    if !weekly_email && !state.subscribed {
        return Ok(None);
    }
    let status = match (weekly_email, state.news, state.subscribed) {
        (false, _, _) => "delivery-disabled",
        (true, false, _) => "news-required",
        (true, true, true) => "delivery-enabled",
        (true, true, false) => "delivery-opted-out",
    };
    let delivery = match state.delivery.as_deref() {
        Some("sent") => Some("delivery-sent"),
        Some("uncertain") => Some("delivery-uncertain"),
        Some("running" | "pending") => Some("delivery-queued"),
        Some("dead" | "done") => Some("delivery-skipped"),
        _ => None,
    };
    Ok(Some(EmailPanel {
        title: message(locale, "email-title")?,
        status: message(locale, status)?,
        delivery: delivery.map(|key| message(locale, key)).transpose()?,
        show_news: weekly_email && !state.news,
        news_label: message(locale, "news-settings")?,
        subscribed: state.subscribed,
        can_enable: weekly_email && state.news,
        csrf,
        week,
        optin: message(locale, "optin")?,
        preferences: message(locale, "preferences")?,
        optout: message(locale, "optout")?,
    }))
}

#[derive(Template)]
#[template(
    path = "playerdata/reports/weekly.html",
    config = "src/hunts.askama.toml"
)]
struct Weekly<'a> {
    report: &'a Report,
    weekly_notes: String,
    email: Option<EmailPanel<'a>>,
    note_label: String,
    character_note: String,
    lang: &'a str,
    title: String,
    sessions: String,
    drops: String,
    duration: String,
    gained: String,
    lost: String,
    start: i64,
    start_date: String,
    end_date: String,
    count: usize,
    seconds: &'a str,
    gain: &'a str,
    loss: &'a str,
}
pub(super) fn weekly(
    locale: Locale,
    report: &Report,
    email: Option<EmailPanel<'_>>,
) -> Result<String> {
    Weekly {
        report,
        weekly_notes: message(locale, "weekly-notes")?,
        email,
        note_label: message(locale, "notes")?,
        character_note: message(locale, "character-note")?,
        lang: locale.code(),
        title: message(locale, "title")?,
        sessions: message(locale, "sessions")?,
        drops: message(locale, "drops")?,
        duration: message(locale, "duration")?,
        gained: message(locale, "gained")?,
        lost: message(locale, "lost")?,
        start: report.week.start,
        start_date: oteryn_db::outbox::OffsetDateTime::from_unix_timestamp(report.week.start)
            .map_err(|_| Error::Invalid)?
            .date()
            .to_string(),
        end_date: oteryn_db::outbox::OffsetDateTime::from_unix_timestamp(report.week.end)
            .map_err(|_| Error::Invalid)?
            .date()
            .to_string(),
        count: report.session_count,
        seconds: &report.duration_seconds,
        gain: &report.experience_gained,
        loss: &report.experience_lost,
    }
    .render()
    .map_err(|_| Error::Unavailable)
}
#[derive(Template)]
#[template(
    source = "<!doctype html><html lang=\"{{ lang }}\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{{ title }}</title><link rel=\"stylesheet\" href=\"/static/css/app.css\"><link rel=\"stylesheet\" href=\"/static/css/tokens.css\"><link rel=\"stylesheet\" href=\"/static/css/components.css\"><body class=\"op-theme\"><main class=\"op-stack\"><h1>{{ title }}</h1><form class=\"op-stack\" method=\"post\"><input type=\"hidden\" name=\"_csrf\" value=\"{{ csrf }}\"><label for=\"note\">{{ title }}</label><p id=\"hint\">{{ hint }}</p><textarea class=\"op-input\" id=\"note\" name=\"body\" rows=\"8\" cols=\"24\" maxlength=\"4000\" aria-describedby=\"hint\">{{ body }}</textarea><button class=\"op-button\">{{ save }}</button></form></main></body></html>",
    ext = "html"
)]
struct Note<'a> {
    lang: &'a str,
    title: String,
    hint: String,
    save: String,
    csrf: &'a str,
    body: &'a str,
}
pub fn note(locale: Locale, csrf: &str, body: &str) -> Result<String> {
    Note {
        lang: locale.code(),
        title: message(locale, "notes")?,
        hint: message(locale, "hint")?,
        save: message(locale, "save")?,
        csrf,
        body,
    }
    .render()
    .map_err(|_| Error::Unavailable)
}

#[derive(Template)]
#[template(
    path = "playerdata/reports/unavailable.html",
    config = "src/hunts.askama.toml"
)]
struct Unavailable<'a> {
    email: Option<EmailPanel<'a>>,
    lang: &'static str,
    title: String,
    unavailable: String,
    notes: String,
    week: i64,
}

pub(super) fn unavailable(
    locale: Locale,
    week: i64,
    email: Option<EmailPanel<'_>>,
) -> Result<String> {
    Unavailable {
        email,
        lang: locale.code(),
        title: message(locale, "title")?,
        unavailable: message(locale, "report-unavailable")?,
        notes: message(locale, "weekly-notes")?,
        week,
    }
    .render()
    .map_err(|_| Error::Unavailable)
}

#[derive(Template)]
#[template(
    path = "playerdata/reports/weekly-note.html",
    config = "src/hunts.askama.toml"
)]
struct WeeklyNote<'a> {
    lang: &'static str,
    title: String,
    reports: Option<String>,
    label: String,
    hint: String,
    save: String,
    export: String,
    weeks: String,
    previous_label: String,
    next_label: String,
    start: time::Date,
    end: time::Date,
    week: i64,
    previous: Option<i64>,
    next: Option<i64>,
    csrf: &'a str,
    body: &'a str,
    error: Option<String>,
}

pub fn weekly_note(
    locale: Locale,
    week: Week,
    clock: i64,
    csrf: &str,
    body: &str,
    invalid: bool,
    reports_enabled: bool,
) -> Result<String> {
    let date = |seconds| {
        time::OffsetDateTime::from_unix_timestamp(seconds)
            .map(|value| value.date())
            .map_err(|_| Error::Invalid)
    };
    WeeklyNote {
        lang: locale.code(),
        title: message(locale, "weekly-notes")?,
        reports: reports_enabled
            .then(|| message(locale, "title"))
            .transpose()?,
        label: message(locale, "notes")?,
        hint: message(locale, "hint")?,
        save: message(locale, "save")?,
        export: message(locale, "weekly-notes-export")?,
        weeks: message(locale, "weeks")?,
        previous_label: message(locale, "previous-week")?,
        next_label: message(locale, "next-week")?,
        start: date(week.start)?,
        end: date(week.end)?,
        week: week.start,
        previous: Week::closed(week.start - 604800, clock)
            .ok()
            .map(|value| value.start),
        next: Week::closed(week.end, clock).ok().map(|value| value.start),
        csrf,
        body,
        error: invalid
            .then(|| message(locale, "weekly-note-invalid"))
            .transpose()?,
    }
    .render()
    .map_err(|_| Error::Unavailable)
}
