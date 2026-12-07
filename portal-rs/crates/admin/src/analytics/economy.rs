//! One world/day only. Game aggregates are never recomputed or combined here.
use super::*;

#[path = "economy_read_store.rs"]
mod economy_read_store;
use economy_read_store::{EconomyCell, EconomyReadStore, Group, UnavailableReason};
use std::collections::HashMap;

#[derive(Template)]
#[template(path = "admin/analytics_economy.html", config = "src/web_askama.toml")]
struct EconomyPage {
    lang: &'static str,
    copy: Option<fluent_bundle::FluentBundle<fluent_bundle::FluentResource>>,
    world: String,
    from: String,
    to: String,
    policy: String,
    groups: Vec<Group>,
}
impl EconomyPage {
    fn text(&self, key: &str) -> String {
        crate::web::translated(self.copy.as_ref(), key)
    }

    fn state(&self, state: &str) -> String {
        self.text(&format!("economy-state-{state}"))
    }

    fn coverage_gap(&self, key: &str) -> String {
        let mut args = fluent_bundle::FluentArgs::new();
        args.set("key", key);
        crate::web::translated_with_args(self.copy.as_ref(), "economy-coverage-gap", Some(&args))
    }

    fn source(&self, group: &Group) -> String {
        self.text(if group.source == "Platform" {
            "economy-source-platform"
        } else {
            "economy-source-game"
        })
    }

    fn unavailable_reason(&self, group: &Group) -> String {
        let key = match group.unavailable_reason {
            Some(UnavailableReason::GameEvidence) => "economy-unavailable",
            Some(UnavailableReason::GameReleaseDelay) => "economy-game-delay",
            Some(UnavailableReason::PlatformReleaseDelay) => "economy-purchased-delay",
            None => return String::new(),
        };
        self.text(key)
    }

    fn group_label(&self, group: &Group, field: &str) -> String {
        let family = match group.family.as_str() {
            "economy_circulation_daily" => "circulation",
            "economy_flows_daily" => "flows",
            "economy_trades_daily" => "trades",
            "economy_market_daily" => "market",
            "economy_store_daily" => "store",
            _ => "purchased",
        };
        self.text(&format!("economy-{family}-{field}"))
    }
}

struct Point<'a> {
    value: &'a str,
    maximum: Option<u128>,
}

impl EconomyPage {
    fn chart_rows<'a>(&self, group: &'a Group) -> Vec<(&'a EconomyCell, Vec<Point<'a>>)> {
        let series = |key: &'a str| {
            if group.source == "Platform" {
                key
            } else if group.family == "economy_store_daily" {
                key.split_once('/').map_or(key, |(_, currency)| currency)
            } else {
                ""
            }
        };
        let plotted = |state: &str| matches!(state, "visible" | "low_n");
        let mut maxima = HashMap::<(&str, usize), u128>::new();
        for cell in group.cells.iter().filter(|cell| plotted(&cell.state)) {
            for (index, value) in cell.values.iter().enumerate() {
                if let Ok(value) = value.parse::<u128>() {
                    let max = maxima.entry((series(&cell.key), index)).or_insert(1);
                    *max = (*max).max(value);
                }
            }
        }
        group
            .cells
            .iter()
            .map(|cell| {
                let points = cell
                    .values
                    .iter()
                    .enumerate()
                    .map(|(index, value)| Point {
                        value,
                        maximum: if plotted(&cell.state) && value.parse::<u128>().is_ok() {
                            maxima.get(&(series(&cell.key), index)).copied()
                        } else {
                            None
                        },
                    })
                    .collect();
                (cell, points)
            })
            .collect()
    }
}

pub(super) async fn read<I: StaffSession, A: AccountStateReader>(
    s: Arc<Context<I, A>>,
    request: Request,
    context: AuditContext,
) -> Response {
    let selection = match selection(request.uri().query(), request.uri().path()) {
        Ok(v)
            if v.end
                .zip(v.start)
                .is_some_and(|(end, start)| end - start == 86400 && start % 86400 == 0)
                && v.family.is_some_and(wire::Family::economy) =>
        {
            v
        }
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    let start = selection.start.unwrap_or_default();
    let end = selection.end.unwrap_or_default();
    let (request, groups, expired) = match EconomyReadStore::new(&s.pool, &s.config)
        .read(request, context, selection.world, start, end)
        .await
    {
        Ok(view) => view,
        Err(status) => return status.into_response(),
    };
    if request.uri().path().ends_with("/data") {
        return axum::Json(json!({"state":if expired {"expired"} else if groups.iter().all(|g|g.state=="unavailable") {"unavailable"} else {"available"},"groups":groups})).into_response();
    }
    let lang = oteryn_web::Language::for_request(&request).code();
    let mut copy = crate::web::translations(lang);
    if let Some(bundle) = &mut copy {
        bundle.set_use_isolating(false);
    }
    let page = EconomyPage {
        lang,
        copy,
        world: selection.world.map(|v| v.to_string()).unwrap_or_default(),
        from: input_time(start),
        to: input_time(end),
        policy: s.config.privacy.clone(),
        groups,
    };
    match page.render() {
        Ok(html) => Html(html).into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn economy_unavailable_copy_follows_the_page_locale() -> Result<(), askama::Error> {
        for (lang, expected, other) in [
            (
                "pl",
                "Wymagana jest zaakceptowana baza ponownej synchronizacji",
                "accepted resync baseline",
            ),
            (
                "en",
                "accepted resync baseline",
                "Wymagana jest zaakceptowana baza ponownej synchronizacji",
            ),
        ] {
            let page = EconomyPage {
                lang,
                copy: crate::web::translations(lang),
                world: String::new(),
                from: String::new(),
                to: String::new(),
                policy: String::new(),
                groups: vec![Group {
                    family: "economy_circulation_daily".into(),
                    source: "Game",
                    columns: "",
                    state: "unavailable",
                    unavailable_reason: Some(UnavailableReason::GameEvidence),
                    epoch: String::new(),
                    revision: String::new(),
                    cut: String::new(),
                    age: 0,
                    last_update: None,
                    cut_at: String::new(),
                    cells: vec![],
                }],
            };
            let heading = page.group_label(&page.groups[0], "title");
            let html = page.render()?;
            assert_eq!(
                html.matches(&format!("<h2>{heading}</h2>")).count(),
                1,
                "{lang}"
            );
            assert_eq!(html.matches(expected).count(), 1, "{lang}");
            assert!(html.contains(expected), "{lang}");
            assert!(!html.contains(other), "{lang}");
            assert!(html.contains(r#"data-state="unavailable""#));
        }
        Ok(())
    }
}
