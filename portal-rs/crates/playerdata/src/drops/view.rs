use super::{Error, Records};
use askama::Template;
use fluent_bundle::{FluentBundle, FluentResource};
use unic_langid::langid;
use uuid::Uuid;

#[derive(Debug, Clone, Copy)]
pub enum Language {
    Polish,
    English,
}

pub(super) struct Visit {
    pub session_id: Uuid,
    pub started_at: i64,
    pub ended_at: i64,
    pub active_seconds: i64,
}

pub(super) struct DropRow<'a> {
    pub item: &'a str,
    pub quantity: i64,
    pub occurred_at: i64,
}

#[derive(Template)]
#[template(
    source = r#"<!doctype html>
<html lang="{{ lang }}"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>{{ title }}</title>{% if routed %}<link rel="stylesheet" href="/static/playerdata/hunts.css">{% endif %}</head>
<body><main{% if routed %} class="hunts"{% endif %}><h1>{{ title }}</h1>
{% if routed %}<p><a href="/{{ lang }}/account/hunts">{{ back }}</a></p><p>{{ scope }}</p>{% endif %}
<h2>{{ records }}</h2><dl>
<dt>{{ experience }}</dt><dd>{{ exp_value }}</dd>
<dt>{{ duration }}</dt><dd>{{ duration_value }}</dd>
<dt>{{ boss }}</dt><dd>{{ unavailable }}</dd>
</dl>
<h3>{{ profit }}</h3>{% if rankings.profit.is_empty() %}<p>{{ unavailable }}</p>{% endif %}
{% for (basis, record) in rankings.profit %}
<p>{{ basis_label }}: {% for ch in basis.chars() %}{{ ch }}<wbr>{% endfor %}</p><p>{{ record.value }}</p>
{% endfor %}
<h3>{{ loot }}</h3>{% if rankings.loot.is_empty() %}<p>{{ unavailable }}</p>{% endif %}
{% for (basis, record) in rankings.loot %}
<p>{{ basis_label }}: {% for ch in basis.chars() %}{{ ch }}<wbr>{% endfor %}</p><p>{{ record.value }}</p>
{% endfor %}
<h2>{{ drops }}</h2>{% if drop_rows.is_empty() %}<p>{{ drops_empty }}</p>{% endif %}<ul>
{% for drop in drop_rows %}<li><p>{% if routed %}{{ drop.item }}{% else %}{% for ch in drop.item.chars() %}{{ ch }}<wbr>{% endfor %}{% endif %}</p><dl><dt>{{ quantity }}</dt><dd>{{ drop.quantity }}</dd><dt>{{ occurred }}</dt><dd>{{ drop.occurred_at }}</dd></dl></li>{% endfor %}
</ul><h2>{{ chronicle }}</h2>{% if visits.is_empty() %}<p>{{ empty }}</p>{% endif %}<ol>
{% for session in visits %}<li>{% if routed %}<a href="/{{ lang }}/account/hunts/{{ session.session_id }}">{{ details }}</a>{% endif %}<dl><dt>{{ started }}</dt><dd>{{ session.started_at }}</dd><dt>{{ ended }}</dt><dd>{{ session.ended_at }}</dd><dt>{{ seconds }}</dt><dd>{{ session.active_seconds }}</dd></dl></li>{% endfor %}
</ol></main></body></html>"#,
    ext = "html"
)]
struct Page<'a> {
    rankings: &'a Records,
    visits: &'a [Visit],
    drop_rows: &'a [DropRow<'a>],
    routed: bool,
    back: String,
    scope: String,
    details: String,
    lang: &'a str,
    title: String,
    records: String,
    experience: String,
    duration: String,
    boss: String,
    unavailable: String,
    profit: String,
    loot: String,
    basis_label: String,
    drops: String,
    empty: String,
    drops_empty: String,
    quantity: String,
    occurred: String,
    chronicle: String,
    started: String,
    ended: String,
    seconds: String,
    exp_value: String,
    duration_value: String,
}

pub(super) fn render(
    rankings: &Records,
    visits: &[Visit],
    drop_rows: &[DropRow<'_>],
    language: Language,
    routed: bool,
) -> Result<String, Error> {
    let (lang, id, resource) = match language {
        Language::Polish => ("pl", langid!("pl"), include_str!("pl.ftl")),
        Language::English => ("en", langid!("en"), include_str!("en.ftl")),
    };
    let resource = FluentResource::try_new(resource.to_owned()).map_err(|_| Error::Unavailable)?;
    let mut bundle = FluentBundle::new(vec![id]);
    bundle
        .add_resource(resource)
        .map_err(|_| Error::Unavailable)?;
    let text = |key: &str| -> Result<String, Error> {
        let pattern = bundle
            .get_message(key)
            .and_then(|m| m.value())
            .ok_or(Error::Unavailable)?;
        let mut errors = Vec::new();
        let value = bundle
            .format_pattern(pattern, None, &mut errors)
            .into_owned();
        if errors.is_empty() {
            Ok(value)
        } else {
            Err(Error::Unavailable)
        }
    };
    Page {
        rankings,
        visits,
        drop_rows,
        routed,
        back: text("back")?,
        scope: text("scope")?,
        details: text("details")?,
        lang,
        title: text("title")?,
        records: text("records")?,
        experience: text("experience")?,
        duration: text("duration")?,
        boss: text("boss")?,
        unavailable: text("unavailable")?,
        profit: text("profit")?,
        loot: text("loot")?,
        basis_label: text("basis")?,
        drops: text("drops")?,
        empty: text("empty")?,
        drops_empty: text(if routed { "drops-empty" } else { "empty" })?,
        quantity: text("quantity")?,
        occurred: text("occurred")?,
        chronicle: text("chronicle")?,
        started: text("started")?,
        ended: text("ended")?,
        seconds: text("seconds")?,
        exp_value: rankings
            .experience
            .as_ref()
            .map(|r| r.value.to_string())
            .unwrap_or(text("unavailable")?),
        duration_value: rankings
            .duration
            .as_ref()
            .map(|r| r.value.to_string())
            .unwrap_or(text("unavailable")?),
    }
    .render()
    .map_err(|_| Error::Unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn renders_localized_mobile_document() -> Result<(), Error> {
        let records = Records::default();
        let pl = render(&records, &[], &[], Language::Polish, false)?;
        let en = render(&records, &[], &[], Language::English, false)?;
        assert!(pl.contains("Dziennik postaci"));
        assert!(en.contains("Character journal"));
        assert!(en.contains("name=\"viewport\""));
        assert!(en.contains("<main>"));
        assert!(!en.contains("<script"));
        Ok(())
    }
}
