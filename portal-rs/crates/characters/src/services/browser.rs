use super::*;
use askama::Template;
use axum::{
    http::{StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
};
use fluent_bundle::{FluentArgs, FluentBundle, FluentResource};
use std::collections::BTreeMap;
use world_transfer::{Change, ConfirmedRequest, Flags, Sex, Store, TRANSFER_PRICE};
#[derive(Template)]
#[template(path = "services/manage.html", config = "src/services/askama.toml")]
struct Page {
    lang: String,
    character: String,
    name: String,
    csrf: String,
    schedule_id: String,
    cancel_id: String,
    rename_id: String,
    deletion_id: String,
    schedule_confirmation: String,
    cancel_confirmation: String,
    schedule: bool,
    cancel: bool,
    rename: bool,
    deadline: String,
    remaining: String,
    lifecycle: &'static str,
    sudo: bool,
    overview_enabled: bool,
    lock_message: Option<String>,
    lock_quote: Option<String>,
    price: String,
    credit: bool,
    operations: Vec<Operation>,
    worlds: Vec<(Uuid, String)>,
    sex_change: bool,
    world_id: Uuid,
    character_revision: u64,
    world_transfer_id: Uuid,
    sex_change_id: Uuid,
    transfer_price: i64,
}
impl Page {
    fn overview_enabled(&self) -> bool {
        self.overview_enabled
    }

    fn t(&self, key: &str) -> String {
        text(&self.lang, key)
    }
}
pub(crate) fn text(lang: &str, key: &str) -> String {
    localized(lang, key, None)
}

fn localized(lang: &str, key: &str, args: Option<&FluentArgs<'_>>) -> String {
    let source = if lang == "en" {
        include_str!("../../../../templates/services/en.ftl")
    } else {
        include_str!("../../../../templates/services/pl.ftl")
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
        .map(|p| bundle.format_pattern(p, args, &mut vec![]).into_owned())
        .unwrap_or_default()
}
pub(super) fn private(mut response: Response) -> Response {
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
pub(super) fn error(lang: &str, e: Error) -> Response {
    let key = match e {
        Error::BadInput => "bad-input",
        Error::NameNotAllowed => "name-not-allowed",
        Error::Denied | Error::Unauthorized => "denied",
        Error::Conflict => "conflict",
        _ => "unavailable",
    };
    let message = text(lang, key);
    let mut response = (super::transport::status(&e), message.clone()).into_response();
    // The shared error page replaces this body; it keeps the text only from here.
    // "unavailable" is one word, so the page's own description says more.
    if key != "unavailable" {
        response
            .extensions_mut()
            .insert(oteryn_ui::RefusalMessage(message));
    }
    private(response)
}
/// Called from the web router after session authentication; no account is read from input.
pub async fn show(
    pool: &PgPool,
    actor: Option<Uuid>,
    character: &str,
    lang: &str,
    csrf: String,
) -> Response {
    show_with(
        &Services::new(pool.clone(), configured()),
        actor,
        character,
        lang,
        csrf,
        oteryn_identity::navigation::sudo_enabled(),
    )
    .await
}
pub(super) async fn show_with(
    services: &Services,
    actor: Option<Uuid>,
    character: &str,
    lang: &str,
    csrf: String,
    sudo: bool,
) -> Response {
    let pool = &services.pool;
    if !services.settings.enabled {
        return private(StatusCode::NOT_FOUND.into_response());
    }
    if !matches!(lang, "pl" | "en") {
        return error("en", Error::BadInput);
    }
    let Some(actor) = actor else {
        return private(Redirect::to(&format!("/{lang}/login")).into_response());
    };
    let result = async {
        let character = wire::identifier(character)?;
        let mut tx = pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .execute(&mut *tx)
            .await?;
        let state = services.owner_view(&mut tx, actor, character).await?;
        let current = services.latest_game_time(&mut tx).await?;
        let actions = services
            .owner_actions(&mut tx, actor, character, &state, current, sudo)
            .await?;
        let OwnerActions {
            lock,
            waiting,
            can_mutate,
            credit,
            schedule,
            cancel,
            rename,
        } = actions;
        let mut operations = history(&mut tx, actor, Some(character), lang).await?;
        operations.extend(placement_history(&mut tx, actor, character).await?);
        let placement_ready = can_mutate && state.lifecycle == "ACTIVE";
        let worlds = if placement_ready
            && services.settings.placement.world_transfer
            && services.settings.wallet_enabled
        {
            sqlx::query_as(
                "SELECT id, name FROM world_status
                 WHERE world_transfer_eligible AND id<>$1
                   AND EXISTS(SELECT FROM world_status WHERE id=$1 AND world_transfer_eligible)
                 ORDER BY name,id",
            )
            .bind(state.world_id)
            .fetch_all(&mut *tx)
            .await?
        } else {
            Vec::new()
        };
        let (deletion_id, effective) = state
            .deletion
            .map(|(id, _, effective)| (id, Some(effective)))
            .unwrap_or_default();
        let schedule_id = Uuid::now_v7();
        let cancel_id = Uuid::now_v7();
        let session_hash: Option<Vec<u8>> = if schedule || cancel {
            sqlx::query_scalar(
                "SELECT id_hash FROM web_sessions WHERE account_id=$1 AND csrf_token=$2
                 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
            )
            .bind(actor)
            .bind(&csrf)
            .fetch_optional(&mut *tx)
            .await?
        } else {
            None
        };
        let confirmation = DeletionConfirmation {
            name: state.name.clone(),
            revision: state.character_revision,
        };
        let proof_for = |request_id, deletion| {
            session_hash
                .as_deref()
                .map(|key| {
                    deletion_proof(key, actor, character, request_id, deletion, &confirmation)
                })
                .transpose()
                .map(|proof| proof.map(hex::encode).unwrap_or_default())
        };
        let schedule_confirmation = proof_for(schedule_id, None)?;
        let cancel_confirmation = proof_for(cancel_id, Some(deletion_id))?;
        let price = services
            .settings
            .rename_price
            .as_ref()
            .filter(|p| p.valid());
        let page = Page {
            operations,
            worlds,
            sex_change: placement_ready && services.settings.placement.sex_change,
            world_id: state.world_id,
            character_revision: state.character_revision,
            world_transfer_id: Uuid::now_v7(),
            sex_change_id: Uuid::now_v7(),
            transfer_price: TRANSFER_PRICE,
            lang: lang.into(),
            character: character.to_string(),
            name: state.name.clone(),
            csrf,
            schedule_id: schedule_id.to_string(),
            cancel_id: cancel_id.to_string(),
            schedule_confirmation,
            cancel_confirmation,
            rename_id: Uuid::now_v7().to_string(),
            deletion_id: deletion_id.to_string(),
            schedule,
            cancel,
            rename,
            deadline: effective
                .filter(|_| !waiting)
                .map(|value| deadline(lang, value))
                .unwrap_or_default(),
            remaining: effective
                .filter(|_| !waiting)
                .map(|date| remaining(lang, current, date))
                .unwrap_or_default(),
            lifecycle: if waiting {
                "awaiting-projection"
            } else if let Some(date) = effective {
                if current < date {
                    "deletion-pending"
                } else {
                    "deletion-deadline-reached"
                }
            } else {
                "active"
            },
            lock_message: lock.message(lang),
            lock_quote: lock.quote(),
            price: price.map(|p| p.coins.to_string()).unwrap_or_default(),
            credit,
            sudo: can_mutate,
            overview_enabled: oteryn_identity::navigation::overview_enabled(),
        };
        page.render().map_err(|_| Error::Unavailable)
    }
    .await;
    match result {
        Ok(html) => private(Html(html).into_response()),
        Err(e) => error(lang, e),
    }
}
pub(crate) struct OwnerActions {
    pub(crate) lock: namelock::Lock,
    waiting: bool,
    can_mutate: bool,
    credit: bool,
    pub schedule: bool,
    pub cancel: bool,
    pub rename: bool,
}

impl Services {
    async fn owner_actions(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        actor: Uuid,
        character: Uuid,
        state: &super::projection::State,
        current: u64,
        sudo: bool,
    ) -> Result<OwnerActions, Error> {
        let waiting = awaiting_projection(tx, character, state.character_revision).await?;
        let clearance = self
            .placement_clearance(tx, actor, character, state)
            .await?;
        let blocked =
            waiting || has_conflict_after_placement(tx, character, Some(actor), clearance).await?;
        let can_mutate = if sudo
            && self.settings.exchange_ready()
            && !blocked
            && oteryn_wallet::value_eligible_snapshot_in(tx, actor).await?
        {
            let generation: String = sqlx::query_scalar(
                "SELECT recovery_generation::text FROM bazaar_game_issuer WHERE singleton",
            )
            .fetch_one(&mut **tx)
            .await?;
            !has_bazaar_custody(tx, character, &generation).await?
        } else {
            false
        };
        let credit: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM character_service_orders WHERE account_id=$1 AND character_id=$2
                   AND financial_state='RECOVERY_REQUIRED' AND credit_used_by IS NULL)",
        )
        .bind(actor)
        .bind(character)
        .fetch_one(&mut **tx)
        .await?;
        let permits = |action: &Action| {
            can_mutate && self.settings.permits(action) && state.permits(action, current).is_ok()
        };
        let schedule = permits(&Action::Schedule);
        let cancel = state.deletion.is_some_and(|(deletion_operation_id, _, _)| {
            permits(&Action::Cancel {
                deletion_operation_id,
            })
        });
        // A restored scope holds fresh scheduling only. An exact cancel of the
        // retained pending schedule stays available (GAME-CHAR-DELETION-V1).
        let schedule_held = schedule && deletion_restore_hold(tx).await?;
        let price_available = self
            .settings
            .rename_price
            .as_ref()
            .is_some_and(|p| p.valid());
        let lock = self.name_lock(tx, character).await?;
        let free = matches!(lock, namelock::Lock::Active(..));
        let rename = permits(&Action::Rename {
            requested_name: String::new(),
        }) && !matches!(lock, namelock::Lock::Held(_))
            && (free || credit || price_available)
            && Self::rename_issuance_open(tx).await?
            && (!self.settings.namelock || !namelock::rename_blocked(tx, character).await?)
            && (free || self.rename_cooldown_elapsed(tx, character).await?);
        Ok(OwnerActions {
            lock,
            waiting,
            can_mutate,
            credit,
            schedule: schedule && !schedule_held,
            cancel,
            rename,
        })
    }

    pub(crate) async fn overview_actions(
        &self,
        account: Uuid,
        character: Uuid,
    ) -> Option<OwnerActions> {
        let mut tx = self.pool.begin().await.ok()?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .execute(&mut *tx)
            .await
            .ok()?;
        let state = self.owner_view(&mut tx, account, character).await.ok()?;
        let current = self.latest_game_time(&mut tx).await.ok()?;
        let actions = self
            .owner_actions(
                &mut tx,
                account,
                character,
                &state,
                current,
                oteryn_identity::navigation::sudo_enabled(),
            )
            .await;
        tx.rollback().await.ok()?;
        actions.ok()
    }
}

/// CSRF is enforced by web's session middleware before form extraction.
/// The recent-auth proof is derived from the same live server session, never form input.
pub async fn submit(
    pool: &PgPool,
    actor: Option<Uuid>,
    character: &str,
    lang: &str,
    recent: Option<SudoProof>,
    fields: Vec<(String, String)>,
) -> Response {
    submit_with(
        &Services::new(pool.clone(), configured()),
        actor,
        character,
        lang,
        recent,
        fields,
    )
    .await
}
pub(super) async fn submit_with(
    services: &Services,
    actor: Option<Uuid>,
    character: &str,
    lang: &str,
    recent: Option<SudoProof>,
    fields: Vec<(String, String)>,
) -> Response {
    if !services.settings.enabled {
        return private(StatusCode::NOT_FOUND.into_response());
    }
    if !matches!(lang, "pl" | "en") {
        return error("en", Error::BadInput);
    }
    let optional_action = fields
        .iter()
        .find(|(name, _)| name == "action")
        .map(|(_, value)| value.as_str());
    // A placement action whose gate is off is an unknown action, as before it
    // existed: the ordinary form parser refuses it after the actor checks.
    let placement = match optional_action {
        Some("world-transfer") => services.settings.placement.world_transfer,
        Some("sex-change") => services.settings.placement.sex_change,
        _ => false,
    };
    let result = async {
        let actor = actor.ok_or(Error::Denied)?;
        let proof = recent.ok_or(Error::Denied)?;
        if !proof.is_for(actor) {
            return Err(Error::Denied);
        }
        if placement {
            let request = parse_placement_form(character, fields)?;
            let store = Store::new(services.clone(), services.settings.placement);
            store.issue(actor, request, &proof).await?;
            return Ok(None);
        }
        let (request, form) = parse_form(character, fields)?;
        let command = match form {
            ConfirmedServiceForm::Deletion(confirmation, submitted) => {
                let schedule = match request.action {
                    Action::Cancel {
                        deletion_operation_id,
                    } => Some(deletion_operation_id),
                    _ => None,
                };
                let expected = deletion_proof(
                    &proof.id_hash,
                    actor,
                    request.character_id,
                    request.request_id,
                    schedule,
                    &confirmation,
                )?;
                use subtle::ConstantTimeEq;
                if !bool::from(expected.ct_eq(&submitted)) {
                    return Err(Error::BadInput);
                }
                services
                    .request_confirmed(actor, request, Some(&proof), Some(confirmation))
                    .await?
            }
            ConfirmedServiceForm::Rename(confirmation) => {
                services
                    .request_in_session(actor, request, Some(&proof), Some(&confirmation))
                    .await?
            }
        };
        Ok(Some(Submitted {
            lang,
            character,
            operation: command.operation_id,
            pending: command.receipt_json.is_none(),
        }))
    }
    .await;
    match result {
        Ok(None) => private(
            Redirect::to(&format!("/{lang}/account/characters/{character}/services"))
                .into_response(),
        ),
        Ok(Some(page)) => match page.render() {
            Ok(html) => private((StatusCode::ACCEPTED, Html(html)).into_response()),
            Err(_) => error(lang, Error::Unavailable),
        },
        Err(e) => error(lang, e),
    }
}
#[derive(Template)]
#[template(path = "services/submitted.html", config = "src/services/askama.toml")]
struct Submitted<'a> {
    lang: &'a str,
    character: &'a str,
    operation: Uuid,
    pending: bool,
}

impl Submitted<'_> {
    fn overview_enabled(&self) -> bool {
        oteryn_identity::navigation::overview_enabled()
    }

    fn t(&self, key: &str) -> String {
        text(self.lang, key)
    }
}

struct Operation {
    character: Option<Uuid>,
    id: Uuid,
    action: &'static str,
    outcome: &'static str,
    detail: Option<String>,
    financial: Option<&'static str>,
    amount: Option<i64>,
}

async fn history(
    tx: &mut Transaction<'_, Postgres>,
    account: Uuid,
    character: Option<Uuid>,
    lang: &str,
) -> Result<Vec<Operation>, Error> {
    sqlx::query(
        "SELECT c.id,o.character_id,c.command,c.state,c.receipt_json,o.financial_state,o.amount,
                o.credit_from IS NOT NULL AS replacement,o.credit_used_by IS NOT NULL AS claimed,
                (c.state='PENDING' AND c.updated_at <= now()-interval '300 seconds')
                OR EXISTS (SELECT 1 FROM character_restore_reopens r
                           WHERE r.operation_id=c.id AND r.new_receipt_id IS NULL)
                OR EXISTS (SELECT 1 FROM character_restore_queue q
                           WHERE q.operation_id=c.id AND q.resolved_at IS NULL
                             AND q.reason<>'character_authority.command_receipt_lost_to_restore') AS review
         FROM character_service_orders o JOIN character_commands c ON c.id=o.operation_id
         WHERE o.account_id=$1 AND c.account_id=$1
           AND (($2::uuid IS NOT NULL AND o.character_id=$2)
             OR ($2::uuid IS NULL AND c.command IN ('ScheduleCharacterDeletion','CancelCharacterDeletion')
                 AND c.state='TERMINAL'))
         ORDER BY o.created_at DESC,o.operation_id DESC LIMIT 20",
    )
    .bind(account)
    .bind(character)
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .map(|row| {
        let command: String = row.try_get("command")?;
        let action = match command.as_str() {
            wire::RENAME => "rename",
            wire::SCHEDULE => "schedule",
            wire::CANCEL => "cancel",
            _ => return Err(Error::Unavailable),
        };
        let (outcome, detail) = if row.try_get("review")? {
            ("reconciling", None)
        } else if row.try_get::<String, _>("state")? == "PENDING" {
            ("pending-state", None)
        } else {
            let raw: String = row.try_get("receipt_json")?;
            let receipt = wire::receipt(raw.as_bytes())?;
            if wire::string(&receipt, "outcome")? == "COMMITTED" {
                let detail = match command.as_str() {
                    wire::RENAME => Some(format!(
                        "{} · {} {} · {}",
                        wire::string(&receipt, "name")?,
                        text(lang, "rename-previous-name"),
                        wire::string(&receipt, "previous_name")?,
                        deadline(lang, wire::number(wire::string(&receipt, "decided_at")?, false)?),
                    )),
                    wire::SCHEDULE => Some(deadline(
                        lang,
                        wire::number(wire::string(&receipt, "deletion_effective_at")?, false)?,
                    )),
                    _ => None,
                };
                ("committed", detail)
            } else if matches!(command.as_str(), wire::SCHEDULE | wire::CANCEL)
                && wire::string(&receipt, "result_code")? == "CHAR_CMD_CHARACTER_IN_SESSION"
            {
                ("deletion-in-session", None)
            } else if command == wire::RENAME
                && wire::string(&receipt, "result_code")? == "CHAR_CMD_CHARACTER_IN_SESSION"
            {
                ("rename-in-session", None)
            } else {
                ("rejected", None)
            }
        };
        let financial = match row.try_get::<String, _>("financial_state")?.as_str() {
            "RESERVED" => Some("coins-reserved"),
            "SETTLED" => Some("coins-settled"),
            "RELEASED" => Some("coins-released"),
            "RECOVERY_REQUIRED" if row.try_get("claimed")? => Some("credit-claimed"),
            "RECOVERY_REQUIRED" => Some("free-restore"),
            "FREE" if row.try_get("replacement")? => Some("replacement"),
            "FREE" => None,
            _ => return Err(Error::Unavailable),
        };
        Ok(Operation {
            id: row.try_get("id")?,
            character: Some(row.try_get("character_id")?),
            action,
            outcome,
            detail,
            financial,
            amount: if matches!(
                financial,
                Some("coins-reserved" | "coins-settled" | "coins-released")
            ) {
                row.try_get("amount")?
            } else {
                None
            },
        })
    })
    .collect()
}

pub(crate) struct DeletionOutcome {
    pub name: String,
    pub action: String,
    pub outcome: String,
    pub detail: Option<String>,
    pub id: Uuid,
}

impl Services {
    pub(crate) async fn deletion_outcomes(
        &self,
        account: Uuid,
        lang: &str,
    ) -> Result<Vec<DeletionOutcome>, Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .execute(&mut *tx)
            .await?;
        let operations = history(&mut tx, account, None, lang).await?;
        let mut outcomes = Vec::with_capacity(operations.len());
        for operation in operations {
            let Some(character) = operation.character else {
                continue;
            };
            // History can retain terminal evidence across a stale feed, provided
            // the current epoch and restore fences still qualify it.
            let state = self
                .projected_state(&mut tx, account, character, false)
                .await
                .ok();
            let finalized = operation.action == "schedule"
                && operation.outcome == "committed"
                && state.as_ref().is_some_and(|(state, _)| {
                    state.lifecycle == "DELETED"
                        && state.deletion.is_some_and(|(id, _, _)| id == operation.id)
                });
            outcomes.push(DeletionOutcome {
                name: state.map_or_else(|| character.to_string(), |(state, _)| state.name),
                action: text(lang, operation.action),
                outcome: text(
                    lang,
                    if finalized {
                        "deletion-finalized"
                    } else {
                        operation.outcome
                    },
                ),
                detail: if finalized { None } else { operation.detail },
                id: operation.id,
            });
        }
        tx.rollback().await?;
        Ok(outcomes)
    }
}

async fn placement_history(
    tx: &mut Transaction<'_, Postgres>,
    account: Uuid,
    character: Uuid,
) -> Result<Vec<Operation>, Error> {
    let rows = sqlx::query(
        "SELECT r.operation_id, r.destination_world_id IS NOT NULL AS transfer, o.state, o.amount,
                w.name AS destination_name
         FROM character_placement_requests r JOIN character_placement_orders o USING (operation_id)
         LEFT JOIN world_status w ON w.id=r.destination_world_id
         WHERE r.account_id=$1 AND r.character_id=$2
         ORDER BY r.created_at DESC,r.operation_id DESC LIMIT 20",
    )
    .bind(account)
    .bind(character)
    .fetch_all(&mut **tx)
    .await?;
    rows.into_iter()
        .map(|row| {
            let transfer: bool = row.try_get("transfer")?;
            let (outcome, disposition) = match row.try_get::<String, _>("state")?.as_str() {
                "PENDING" => ("pending-state", Some("coins-reserved")),
                "RECONCILE" => ("reconciling", Some("coins-reserved")),
                "COMMITTED" => ("committed", Some("coins-settled")),
                "REFUSED" => ("rejected", Some("coins-released")),
                "COMPENSATED" => ("rejected", None),
                _ => return Err(Error::Unavailable),
            };
            Ok(Operation {
                character: None,
                id: row.try_get("operation_id")?,
                action: if transfer {
                    "world-transfer"
                } else {
                    "sex-change"
                },
                outcome,
                detail: row.try_get("destination_name")?,
                financial: disposition.filter(|_| transfer),
                amount: row.try_get("amount")?,
            })
        })
        .collect()
}

fn remaining(lang: &str, current: u64, effective: u64) -> String {
    let remaining = effective.saturating_sub(current);
    if remaining == 0 {
        return String::new();
    }
    if remaining < 60 {
        return text(lang, "grace-final-minute");
    }
    let mut args = FluentArgs::new();
    args.set("days", remaining / 86400);
    args.set("hours", (remaining / 3600) % 24);
    args.set("minutes", (remaining / 60) % 60);
    localized(lang, "grace-remaining", Some(&args))
}

fn confirmed_fields(
    fields: Vec<(String, String)>,
) -> Result<(String, Uuid, BTreeMap<String, String>), Error> {
    let mut map = BTreeMap::new();
    for (k, v) in fields {
        if map.insert(k, v).is_some() {
            return Err(Error::BadInput);
        }
    }
    let action = map.remove("action").ok_or(Error::BadInput)?;
    let request_id = wire::identifier(&map.remove("request_id").ok_or(Error::BadInput)?)?;
    let csrf = map.remove("_csrf").ok_or(Error::BadInput)?;
    if csrf.len() != 64 {
        return Err(Error::BadInput);
    }
    if map.remove("confirm").as_deref() != Some("yes") {
        return Err(Error::BadInput);
    }
    Ok((action, request_id, map))
}

fn parse_placement_form(
    character: &str,
    fields: Vec<(String, String)>,
) -> Result<ConfirmedRequest, Error> {
    let (action, request_id, mut map) = confirmed_fields(fields)?;
    let source_world_id = wire::identifier(&map.remove("source_world_id").ok_or(Error::BadInput)?)?;
    let expected_character_revision = wire::number(
        &map.remove("character_revision").ok_or(Error::BadInput)?,
        false,
    )?;
    let change = match action.as_str() {
        "world-transfer" => {
            let accepted_price = map.remove("accepted_price").ok_or(Error::BadInput)?;
            if accepted_price.parse::<i64>().ok() != Some(TRANSFER_PRICE) {
                return Err(Error::Conflict);
            }
            Change::WorldTransfer {
                destination_world_id: wire::identifier(
                    &map.remove("destination_world_id").ok_or(Error::BadInput)?,
                )?,
            }
        }
        "sex-change" => Change::SexChange {
            requested_sex: match map.remove("requested_sex").as_deref() {
                Some("1") => Sex::Female,
                Some("2") => Sex::Male,
                _ => return Err(Error::BadInput),
            },
        },
        _ => return Err(Error::BadInput),
    };
    if !map.is_empty() {
        return Err(Error::BadInput);
    }
    Ok(ConfirmedRequest {
        request_id,
        operation_id: Uuid::now_v7(),
        character_id: wire::identifier(character)?,
        source_world_id,
        expected_character_revision,
        change,
        policy_revision: 3,
        expires_at: 0, // Calculated inside the issuance transaction.
    })
}

// HMAC-SHA256 uses the server-only session hash as a fixed 32-byte key.
// The domain and complete form scope prevent replay against another request.
fn deletion_proof(
    key: &[u8],
    actor: Uuid,
    character: Uuid,
    request: Uuid,
    schedule: Option<Uuid>,
    confirmation: &DeletionConfirmation,
) -> Result<[u8; 32], Error> {
    let key: &[u8; 32] = key.try_into().map_err(|_| Error::Unavailable)?;
    let payload = serde_json::to_vec(&(
        "character-deletion-confirmation-v1",
        actor,
        character,
        request,
        schedule,
        confirmation,
    ))
    .map_err(|_| Error::BadInput)?;
    let mut inner_pad = [0x36; 64];
    let mut outer_pad = [0x5c; 64];
    for (index, byte) in key.iter().enumerate() {
        inner_pad[index] ^= byte;
        outer_pad[index] ^= byte;
    }
    let inner = Sha256::new()
        .chain_update(inner_pad)
        .chain_update(payload)
        .finalize();
    Ok(Sha256::new()
        .chain_update(outer_pad)
        .chain_update(inner)
        .finalize()
        .into())
}

enum ConfirmedServiceForm {
    Deletion(DeletionConfirmation, [u8; 32]),
    Rename(RenameConfirmation),
}

fn parse_form(
    character: &str,
    fields: Vec<(String, String)>,
) -> Result<(Request, ConfirmedServiceForm), Error> {
    let (action, request_id, mut map) = confirmed_fields(fields)?;
    let accepted_price = if action == "rename" {
        Some(
            map.remove("accepted_price")
                .ok_or(Error::BadInput)?
                .parse::<i64>()
                .map_err(|_| Error::BadInput)?,
        )
    } else {
        None
    };
    let action = match action.as_str() {
        "schedule" => Action::Schedule,
        "cancel" => Action::Cancel {
            deletion_operation_id: wire::identifier(
                &map.remove("deletion_operation_id").ok_or(Error::BadInput)?,
            )?,
        },
        "rename" => Action::Rename {
            requested_name: map.remove("requested_name").ok_or(Error::BadInput)?,
        },
        _ => return Err(Error::BadInput),
    };
    let name = map.remove("confirmed_name").ok_or(Error::BadInput)?;
    wire::display_name(&name)?;
    let form = if matches!(action, Action::Rename { .. }) {
        let revision = wire::number(
            &map.remove("confirmed_revision").ok_or(Error::BadInput)?,
            false,
        )?;
        ConfirmedServiceForm::Rename(RenameConfirmation {
            name,
            revision,
            lock_quote: map.remove("namelock"),
        })
    } else {
        let revision = wire::number(
            &map.remove("character_revision").ok_or(Error::BadInput)?,
            false,
        )?;
        let raw = map.remove("deletion_confirmation").ok_or(Error::BadInput)?;
        let mut proof = [0; 32];
        hex::decode_to_slice(raw, &mut proof).map_err(|_| Error::BadInput)?;
        ConfirmedServiceForm::Deletion(DeletionConfirmation { name, revision }, proof)
    };
    if !map.is_empty() {
        return Err(Error::BadInput);
    }
    action_json(&action)?;
    Ok((
        Request {
            accepted_price,
            request_id,
            character_id: wire::identifier(character)?,
            action,
        },
        form,
    ))
}

pub struct SudoProof {
    id_hash: Vec<u8>,
    account: Uuid,
}

impl std::fmt::Debug for SudoProof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SudoProof").finish_non_exhaustive()
    }
}

impl SudoProof {
    pub(super) fn is_for(&self, account: Uuid) -> bool {
        self.account == account
    }

    /// Match the session actually selected by the browser middleware.
    pub fn matches_session(&self, hash: &[u8]) -> bool {
        use subtle::ConstantTimeEq;
        self.id_hash.ct_eq(hash).into()
    }

    pub(super) async fn revalidate_live(&self, tx: &mut PgConnection) -> Result<(), Error> {
        if !oteryn_db::live_browser_session(tx, self.account, &self.id_hash).await? {
            return Err(Error::Denied);
        }
        self.revalidate(tx).await
    }

    pub(super) async fn revalidate(&self, tx: &mut PgConnection) -> Result<(), Error> {
        if !oteryn_db::live_browser_session(tx, self.account, &self.id_hash).await? {
            return Err(Error::Denied);
        }
        sqlx::query(
            "SELECT 1 FROM web_sessions WHERE id_hash=$1 AND account_id=$2
            AND sudo_until>clock_timestamp()",
        )
        .bind(&self.id_hash)
        .bind(self.account)
        .fetch_optional(tx)
        .await?
        .ok_or(Error::Denied)?;
        Ok(())
    }
}

/// Checks the live session selected by web, including idle/absolute expiry and
/// sudo. Duplicate cookies and mismatched account state fail closed.
pub async fn recent(
    pool: &PgPool,
    actor: Option<Uuid>,
    headers: &axum::http::HeaderMap,
) -> Option<SudoProof> {
    let actor = actor?;
    let mut cookies = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|h| h.to_str().ok())
        .flat_map(|h| h.split(';'))
        .filter_map(|s| s.trim().split_once('='))
        .filter(|(k, _)| *k == "__Host-oteryn_session");
    let (_, token) = cookies.next()?;
    if cookies.next().is_some()
        || token.len() != 64
        || !token
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return None;
    }
    let id_hash = Sha256::digest(token.as_bytes()).to_vec();
    sqlx::query(
        "SELECT 1 FROM web_sessions WHERE id_hash=$1 AND account_id=$2
        AND sudo_until>now() AND idle_expires_at>now() AND absolute_expires_at>now()",
    )
    .bind(&id_hash)
    .bind(actor)
    .fetch_optional(pool)
    .await
    .ok()??;
    Some(SudoProof {
        id_hash,
        account: actor,
    })
}
pub(crate) fn browser_enabled() -> bool {
    std::env::var("OTERYN_CHARACTER_SERVICES_ENABLED").as_deref() == Ok("true")
}

static EXCHANGE_AUTHORITY: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// Publish the qualified private listener's command authority at host startup.
pub fn configure_exchange(authority: Option<String>) {
    EXCHANGE_AUTHORITY.get_or_init(|| authority.filter(|authority| valid_authority(authority)));
}

pub fn configured() -> Settings {
    let yes = |key| std::env::var(key).as_deref() == Ok("true");
    // Freshness is explicitly qualified only for testing/preproduction here.
    let qualified = matches!(
        std::env::var("OTERYN_ENV").as_deref(),
        Ok("testing" | "preprod")
    );
    let command_authority =
        std::env::var("OTERYN_CHARACTER_SERVICES_COMMAND_AUTHORITY").unwrap_or_default();
    let exchange_enabled = yes("OTERYN_CHARACTER_SERVICES_EXCHANGE_ENABLED")
        && EXCHANGE_AUTHORITY.get().and_then(Option::as_deref) == Some(command_authority.as_str());
    Settings {
        enabled: browser_enabled(),
        schedule_deletion: yes("OTERYN_CHARACTER_SERVICES_SCHEDULE_ENABLED"),
        cancel_deletion: yes("OTERYN_CHARACTER_SERVICES_CANCEL_ENABLED"),
        namelock: yes("OTERYN_CHARACTER_NAMELOCK_RENAME_ENABLED"),
        rename: yes("OTERYN_CHARACTER_SERVICES_RENAME_ENABLED"),
        placement: Flags {
            world_transfer: qualified
                && yes("OTERYN_CHARACTER_SERVICES_WORLD_TRANSFER_ENABLED")
                && yes("PORTAL_CHARACTER_SERVICES_WORLD_TRANSFER_CAPABILITY"),
            sex_change: qualified
                && yes("OTERYN_CHARACTER_SERVICES_SEX_CHANGE_ENABLED")
                && yes("PORTAL_CHARACTER_SERVICES_SEX_CHANGE_CAPABILITY"),
        },
        projection_enabled: yes("OTERYN_CHARACTER_SERVICES_PROJECTION_ENABLED"),
        exchange_enabled,
        wallet_enabled: yes("OTERYN_WALLET_ENABLED"),
        command_authority,
        projection_authority: std::env::var("OTERYN_CHARACTER_SERVICES_PROJECTION_AUTHORITY")
            .unwrap_or_default(),
        clock_uncertainty_seconds: if qualified {
            std::env::var("OTERYN_CHARACTER_SERVICES_CLOCK_UNCERTAINTY_SECONDS")
                .ok()
                .and_then(|s| s.parse().ok())
        } else {
            None
        },
        freshness_seconds: qualified.then_some(30),
        rename_price: price(),
    }
}
fn price() -> Option<Price> {
    Some(Price {
        product_id: std::env::var("OTERYN_CHARACTER_RENAME_PRODUCT_ID").ok()?,
        version: std::env::var("OTERYN_CHARACTER_RENAME_PRODUCT_VERSION")
            .ok()?
            .parse()
            .ok()?,
        coins: std::env::var("OTERYN_CHARACTER_RENAME_PRICE")
            .ok()?
            .parse()
            .ok()?,
    })
}

fn deadline(lang: &str, value: u64) -> String {
    let Some(date) = i64::try_from(value)
        .ok()
        .and_then(|seconds| sqlx::types::time::OffsetDateTime::from_unix_timestamp(seconds).ok())
        .filter(|date| date.year() <= 9999)
    else {
        return match lang {
            "pl" => format!("{value} s od epoki Unix"),
            _ => format!("{value} s since the Unix epoch"),
        };
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
        date.year(),
        u8::from(date.month()),
        date.day(),
        date.hour(),
        date.minute(),
        date.second()
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn form_rejects_duplicates_unknown_actions_and_bad_names() {
        let c = Uuid::now_v7().to_string();
        let fields = || {
            vec![
                ("_csrf".into(), "a".repeat(64)),
                ("action".into(), "rename".into()),
                ("request_id".into(), Uuid::now_v7().to_string()),
                ("confirm".into(), "yes".into()),
                ("requested_name".into(), "Aldric Vale".into()),
                ("accepted_price".into(), "70".into()),
                ("confirmed_name".into(), "Aldric".into()),
                ("confirmed_revision".into(), "8".into()),
            ]
        };
        assert!(parse_form(&c, fields()).is_ok());
        let mut f = fields();
        f.push(("action".into(), "schedule".into()));
        assert!(parse_form(&c, f).is_err());
        let mut f = fields();
        f[1].1 = "sex".into();
        assert!(parse_form(&c, f).is_err());
        let mut f = fields();
        f[4].1 = " A1".into();
        assert!(parse_form(&c, f).is_err());
    }
    #[test]
    fn both_locales_render_accessible_forms_and_unavailable_services() {
        for lang in ["pl", "en"] {
            let mut page = Page {
                lang: lang.into(),
                character: Uuid::now_v7().to_string(),
                name: "Aldric".into(),
                csrf: "a".repeat(64),
                schedule_id: Uuid::now_v7().to_string(),
                cancel_id: Uuid::now_v7().to_string(),
                rename_id: Uuid::now_v7().to_string(),
                deletion_id: String::new(),
                schedule_confirmation: String::new(),
                cancel_confirmation: String::new(),
                schedule: true,
                cancel: false,
                rename: true,
                deadline: String::new(),
                remaining: String::new(),
                lifecycle: "active",
                sudo: true,
                overview_enabled: true,
                lock_message: None,
                lock_quote: None,
                price: "100".into(),
                credit: false,
                operations: vec![],
                worlds: vec![],
                sex_change: false,
                world_id: Uuid::now_v7(),
                character_revision: 8,
                world_transfer_id: Uuid::now_v7(),
                sex_change_id: Uuid::now_v7(),
                transfer_price: TRANSFER_PRICE,
            };
            if let Ok(dir) = std::env::var("PORTAL_T46_RENDER_DIR") {
                std::fs::write(
                    std::path::Path::new(&dir).join(format!("{lang}.html")),
                    page.render().unwrap(),
                )
                .unwrap();
            }
            let html = page.render().unwrap();
            assert!(html.contains("name=\"_csrf\""));
            assert!(html.contains("name=\"confirm\""));
            assert!(html.contains(&page.t("channel-transfer")));
            assert!(html.contains("id=\"cancellation\""));
            assert!(html.contains("href=\"/account\""));
            assert!(!page.t("unavailable").is_empty());
            page.overview_enabled = false;
            assert!(!page.render().unwrap().contains("href=\"/account\""));
        }
    }
}
