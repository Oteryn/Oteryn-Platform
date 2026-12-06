use super::*;
use crate::control::commands::Commands;

pub(super) const PATH: &str = "/console/commands/history";

#[derive(Deserialize)]
pub(super) struct Filters {
    lang: Option<String>,
    operation: Option<String>,
    actor: Option<String>,
    target: Option<String>,
    state: Option<String>,
    before: Option<Uuid>,
}

const STATES: &[&str] = &[
    "pending-approval",
    "scheduled",
    "queued",
    "sent",
    "succeeded",
    "not-delivered",
    "refused",
    "expired",
    "timed-out",
    "needs-reconfirmation",
    "cancelled",
];

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    actor: Uuid,
    operation: String,
    target: serde_json::Value,
    state: String,
}

#[derive(Template)]
#[template(
    path = "admin/command_history.html",
    config = "src/console/templates/askama.toml"
)]
struct History {
    lang: &'static str,
    operation: String,
    actor: String,
    target: String,
    state: String,
    states: &'static [&'static str],
    rows: Vec<Row>,
    next: Option<String>,
}

impl History {
    fn label(&self, key: &str) -> String {
        text(self.lang, key)
    }

    fn state_label(&self, state: &str) -> String {
        self.label(&format!("commands-history-{state}"))
    }
}

pub(super) async fn page(
    State(commands): State<Commands>,
    Extension(context): Extension<CheckContext>,
    headers: HeaderMap,
    Query(filters): Query<Filters>,
) -> Result<Response, StatusCode> {
    commands.enabled().map_err(|_| StatusCode::NOT_FOUND)?;
    let language = super::lang(
        &headers,
        None,
        &Selection {
            lang: filters.lang,
            ..Default::default()
        },
    );
    let auth = commands.authorizer();
    let mut operations = Vec::new();
    for op in crate::control::commands::definitions() {
        if super::commands::can_access(&auth, context, op).await {
            operations.push(op.name);
        }
    }
    if operations.is_empty() {
        return Err(StatusCode::FORBIDDEN);
    }
    let operation = filters.operation.unwrap_or_default();
    let actor = filters.actor.unwrap_or_default();
    let target = filters.target.unwrap_or_default();
    let state = filters.state.unwrap_or_default();
    let actor_id = if actor.is_empty() {
        None
    } else {
        Some(actor.parse::<Uuid>().map_err(|_| StatusCode::BAD_REQUEST)?)
    };
    if target.len() > 256
        || operation.len() > 128
        || (!state.is_empty() && !STATES.contains(&state.as_str()))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    super::commands::view_audit(
        &commands.pool,
        context,
        "console.command.history_viewed",
        "command-history",
    )
    .await?;
    let mut rows: Vec<Row> = sqlx::query_as(include_str!("command_history.sql"))
        .bind(context.account)
        .bind(operations)
        .bind(&operation)
        .bind(actor_id)
        .bind(&target)
        .bind(&state)
        .bind(filters.before)
        .fetch_all(&commands.pool)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    super::commands::view_audit(
        &commands,
        context,
        "console.command.history_viewed",
        "command-history",
    )
    .await?;
    let next = if rows.len() > 50 {
        rows.truncate(50);
        let last = rows.last().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        Some(
            serde_urlencoded::to_string([
                ("lang", language),
                ("operation", &operation),
                ("actor", &actor),
                ("target", &target),
                ("state", &state),
                ("before", &last.id.to_string()),
            ])
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        )
    } else {
        None
    };
    if !rows.is_empty() {
        super::commands::audit_view_with_data(
            &commands.pool,
            context,
            "console.command.history_viewed",
            "commands/history",
            serde_json::json!({"intents": rows.iter().map(|row| row.id).collect::<Vec<_>>() }),
        )
        .await?;
    }
    Ok(oteryn_web::render(&History {
        lang: language,
        operation,
        actor,
        target,
        state,
        states: STATES,
        rows,
        next,
    }))
}

#[cfg(test)]
#[test]
fn adm2_ops_history_renders_unknown_outcome() -> Result<(), askama::Error> {
    let page = History {
        lang: "en",
        operation: String::new(),
        actor: String::new(),
        target: String::new(),
        state: String::new(),
        states: &[],
        next: None,
        rows: vec![Row {
            id: Uuid::nil(),
            actor: Uuid::nil(),
            operation: "world.restart".into(),
            target: serde_json::json!({"world_id": "world-1"}),
            state: "timed-out".into(),
        }],
    };
    let html = page.render()?;
    assert!(html.contains("timed out, outcome unknown"));
    assert!(html.contains(&format!("/console/commands/{}", Uuid::nil())));
    Ok(())
}
