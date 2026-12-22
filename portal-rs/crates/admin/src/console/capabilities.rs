//! Read-only view of configured phase-2 policy and live agent registrations.
//! Pinned phase-3 operations the browser cannot dispatch are listed as unavailable.
use super::*;
use crate::control::{self, catalog};

const PATH: &str = "/admin/console/capabilities";

pub(super) fn routes(console: bool, commands: control::commands::Commands) -> Router {
    if !console || commands.enabled().is_err() {
        return Router::new();
    }
    Router::new().route(PATH, get(page)).with_state(commands)
}

#[derive(Template)]
#[template(
    path = "admin/capabilities.html",
    config = "src/console/templates/askama.toml"
)]
struct Page {
    lang: &'static str,
    rows: Vec<Row>,
}

impl Page {
    fn label(&self, key: &str) -> String {
        text(self.lang, key)
    }
}

struct Row {
    operation: &'static str,
    scope: &'static str,
    risk: String,
    allowed: bool,
    registered: bool,
    supported: bool,
}

impl Row {
    fn state(&self) -> &'static str {
        if !self.supported {
            return "unavailable";
        }
        match (self.allowed, self.registered) {
            (false, _) => "capabilities-disabled",
            (true, false) => "capabilities-not-offered",
            (true, true) => "capabilities-enabled",
        }
    }
}

async fn page(
    State(commands): State<control::commands::Commands>,
    Extension(actor): Extension<CheckContext>,
    headers: HeaderMap,
    Query(query): Query<access::Locale>,
) -> Result<Response, StatusCode> {
    commands
        .authorizer()
        .check(actor, Permission::GameOpsRead)
        .await
        .map_err(|_| StatusCode::FORBIDDEN)?;
    let store = &commands.store;
    let lang = locale::select(query.lang.as_deref(), &headers).ok_or(StatusCode::BAD_REQUEST)?;
    let agents = store
        .current_channel_agents(&commands.pool)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let rows = rows(&commands, &agents, now);
    super::commands::view_audit(&commands.pool, actor, "console.capabilities.viewed", PATH).await?;
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        oteryn_web::render(&Page { lang, rows }),
    )
        .into_response())
}

fn rows(commands: &control::commands::Commands, agents: &[control::Agent], now: i64) -> Vec<Row> {
    let bindings = commands.agent_bindings();
    let phase2 = commands.store.phase2();
    catalog::GAME_OPERATIONS
        .iter()
        .chain(catalog::STAFF_OPERATIONS)
        .filter(|op| matches!(op.phase, 2 | 3))
        .map(|op| {
            let correction = catalog::correction_operation(op.name).is_some();
            let supported = op.phase == 2 || correction;
            let version = if op.phase == 2 {
                catalog::PHASE2_VERSION
            } else {
                catalog::PHASE3_VERSION
            };
            let registered = agents
                .iter()
                .filter(|agent| {
                    agent.connected && control::commands::has_result_authority(bindings, agent, now)
                })
                .any(|agent| {
                    agent.advertised_operations.iter().any(|entry| {
                        entry.operation == op.name
                            && entry.operation_version == version
                            && matches!(
                                (entry.kind, op.kind),
                                (control::Kind::Command, control::signer::Kind::Command)
                                    | (control::Kind::Query, control::signer::Kind::Query)
                            )
                    })
                });
            let command = op.kind == control::signer::Kind::Command;
            Row {
                operation: op.name,
                scope: op.permission,
                risk: format!("{:?}", op.minimum),
                allowed: if !supported {
                    phase2.phase3_operation(op.name, version).is_some()
                } else if command {
                    commands.command(op.name).is_ok()
                } else {
                    phase2.operation(op.name, version).is_some()
                },
                registered: if supported && command {
                    commands.disabled_reason(op, agents, None).is_none()
                } else {
                    registered && commands.signer.is_some()
                },
                supported,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::Store;
    use tower::ServiceExt;

    #[test]
    fn adm2_ops_capability_state_matrix() {
        for (allowed, registered, key) in [
            (false, false, "capabilities-disabled"),
            (false, true, "capabilities-disabled"),
            (true, false, "capabilities-not-offered"),
            (true, true, "capabilities-enabled"),
        ] {
            let row = Row {
                operation: "world.restart",
                scope: "game.world.restart",
                risk: "R3".into(),
                allowed,
                registered,
                supported: true,
            };
            assert_eq!(row.state(), key);
            let row = Row {
                supported: false,
                ..row
            };
            assert_eq!(row.state(), "unavailable");
        }
    }

    #[tokio::test]
    async fn phase3_operations_report_unavailable_in_both_locales()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@localhost/unused")?;
        let phase_3: Vec<_> = catalog::GAME_OPERATIONS
            .iter()
            .filter(|op| op.phase == 3 && catalog::correction_operation(op.name).is_none())
            .map(|op| op.name)
            .collect();
        assert!(!phase_3.is_empty());
        let allowlist = control::Phase2Allowlist::new(
            phase_3
                .iter()
                .chain(&catalog::CORRECTIONS)
                .map(|name| (*name).to_owned())
                .collect(),
        )?;
        let commands = control::commands::Commands::new(
            pool.clone(),
            Store::new(pool, control::Config { enabled: true }).with_phase2_allowlist(allowlist),
            None,
            true,
        );
        let listed = rows(&commands, &[], 0);
        for name in &phase_3 {
            let row = listed
                .iter()
                .find(|row| row.operation == *name)
                .ok_or(*name)?;
            assert!(row.allowed, "{name}");
            assert_eq!(row.state(), "unavailable", "{name}");
        }
        // Corrections have a browser path: allowlisted, they wait for an agent.
        for name in catalog::CORRECTIONS {
            let row = listed
                .iter()
                .find(|row| row.operation == name)
                .ok_or(name)?;
            assert_eq!(row.state(), "capabilities-not-offered", "{name}");
        }
        for row in listed
            .iter()
            .filter(|row| !phase_3.contains(&row.operation))
        {
            assert_ne!(row.state(), "unavailable", "{}", row.operation);
        }
        for lang in ["en", "pl"] {
            let html = oteryn_web::render(&Page {
                lang,
                rows: rows(&commands, &[], 0),
            })
            .into_response();
            let body = axum::body::to_bytes(html.into_body(), usize::MAX).await?;
            let body = String::from_utf8(body.to_vec())?;
            let unavailable = text(lang, "unavailable");
            assert!(!unavailable.is_empty());
            assert_eq!(body.matches(&*unavailable).count(), phase_3.len(), "{lang}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn adm2_ops_capabilities_requires_both_flags() -> Result<(), Box<dyn std::error::Error>> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@localhost/unused")?;
        for (console, enabled) in [(false, false), (true, false), (false, true)] {
            let response = routes(
                console,
                control::commands::Commands::new(
                    pool.clone(),
                    Store::new(pool.clone(), control::Config { enabled }),
                    None,
                    console,
                ),
            )
            .oneshot(axum::http::Request::get(PATH).body(axum::body::Body::empty())?)
            .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
        Ok(())
    }
}
