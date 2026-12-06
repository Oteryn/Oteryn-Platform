//! Read-only view of configured phase-2 policy and live agent registrations.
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
}

impl Row {
    fn state(&self) -> &'static str {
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
        .agents()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let bindings =
        crate::control_http::configured_bindings().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let rows = catalog::GAME_OPERATIONS
        .iter()
        .filter(|op| op.phase == 2)
        .map(|op| {
            let version = catalog::PHASE2_VERSION;
            let registered = agents
                .iter()
                .filter(|agent| {
                    agent.connected
                        && bindings.iter().any(|binding| {
                            binding.agent_id == agent.agent_id
                                && binding.allows_agent_scope(agent)
                                && binding.current_result_key(now).is_some()
                        })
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
            Row {
                operation: op.name,
                scope: op.permission,
                risk: format!("{:?}", op.minimum),
                allowed: if op.kind == control::signer::Kind::Command {
                    commands.operation(op.name).is_ok()
                } else {
                    store.phase2().operation(op.name, version).is_some()
                },
                registered: if op.kind == control::signer::Kind::Command {
                    commands.disabled_reason(op, &agents, None).is_none()
                } else {
                    registered && commands.signer.is_some()
                },
            }
        })
        .collect();
    super::commands::view_audit(&commands.pool, actor, "console.capabilities.viewed", PATH).await?;
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        oteryn_web::render(&Page { lang, rows }),
    )
        .into_response())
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
            };
            assert_eq!(row.state(), key);
        }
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
