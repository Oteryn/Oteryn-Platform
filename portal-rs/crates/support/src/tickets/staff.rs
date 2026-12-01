//! Production staff queue adapter. Domain writes share the admin authorization/audit transaction.
use super::*;
use oteryn_admin::support::{
    Area, Backend, CharacterEnforcement, Command, EnforcementDetails, EnforcementOutcome,
    EnforcementProfile, EnforcementResultState, Error as StaffError, GameSanction,
    GameSanctionIssuer, GameSanctionProfile, Message as StaffMessage, Record,
    StoredEnforcementResult,
};
use sqlx::Row;

#[derive(Debug, Clone)]
pub struct StaffSupport {
    pool: PgPool,
    tickets: Option<Tickets>,
    reports: crate::reports::Reports,
    sanctions: crate::sanctions::Service,
    notifications: Option<Arc<Notifications>>,
    reports_enabled: bool,
    sanctions_enabled: bool,
    character_enabled: bool,
    game_profiles: Vec<GameSanctionProfile>,
}
impl StaffSupport {
    pub fn configured(pool: PgPool) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        Self::configured_from(pool, &|key| std::env::var(key).ok())
    }
    /// [`Self::configured`] reading its configuration through `lookup`.
    pub fn configured_from(
        pool: PgPool,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        let tickets_enabled = lookup("OTERYN_SUPPORT_TICKETS").as_deref() == Some("true");
        let pending_limit =
            lookup("OTERYN_REPORTS_PENDING_LIMIT").map_or(5, |v| v.parse().unwrap_or(0));
        let unjustified_limit =
            lookup("OTERYN_REPORTS_UNJUSTIFIED_LIMIT").map_or(3, |v| v.parse().unwrap_or(0));
        let reports_enabled = lookup("OTERYN_REPORTS_ENABLED").as_deref() == Some("true")
            && (1..=20).contains(&pending_limit)
            && unjustified_limit > 0;
        let sanctions_enabled = lookup("OTERYN_ADMIN_PANEL").as_deref() == Some("true");
        let enforcement = crate::sanctions::enforcement::Settings::from_lookup(lookup);
        let game_profiles = [
            (
                GameSanctionProfile::Mute,
                crate::sanctions::enforcement::Profile::Mute,
            ),
            (
                GameSanctionProfile::Jail,
                crate::sanctions::enforcement::Profile::Jail,
            ),
        ]
        .into_iter()
        .filter(|(_, profile)| enforcement.reader_enabled && enforcement.profiles.enabled(*profile))
        .map(|(profile, _)| profile)
        .collect();
        let notifications = if tickets_enabled || reports_enabled || sanctions_enabled {
            Some(Arc::new(Notifications {
                pool: pool.clone(),
                accounts: Arc::new(web::NotifyAccounts(pool.clone())),
                unsubscribe: oteryn_notify::Unsubscribe::new(
                    lookup("OTERYN_NOTIFY_UNSUBSCRIBE_KEY")
                        .ok_or("missing unsubscribe key")?
                        .into_bytes(),
                    lookup("OTERYN_NOTIFY_UNSUBSCRIBE_URL").ok_or("missing unsubscribe url")?,
                )
                .map_err(|_| "invalid notification configuration")?,
            }))
        } else {
            None
        };
        let tickets = if tickets_enabled {
            Some(Tickets {
                pool: pool.clone(),
                notifications: notifications.clone().ok_or("notifications unavailable")?,
                enabled: true,
                open_limit: 10,
            })
        } else {
            None
        };
        Ok(Self {
            reports: crate::reports::Reports::new(
                pool.clone(),
                crate::reports::Policy {
                    enabled: reports_enabled,
                    pending_limit,
                    unjustified_limit,
                },
            ),
            sanctions: crate::sanctions::Service::new(
                pool.clone(),
                crate::sanctions::Features {
                    sanctions: sanctions_enabled,
                    game_access: false,
                },
            )
            .with_enforcement_profiles(if enforcement.reader_enabled {
                enforcement.profiles
            } else {
                Default::default()
            })
            .with_staff_enforcement(enforcement),
            pool,
            tickets,
            notifications,
            reports_enabled,
            sanctions_enabled,
            character_enabled: lookup("PORTAL_STAFF_CHARACTER_ENFORCEMENT_ENABLED").as_deref()
                == Some("true"),
            game_profiles,
        })
    }
    fn available(&self, area: Area) -> std::result::Result<(), StaffError> {
        if match area {
            Area::Tickets => self.tickets.is_some(),
            Area::Reports => self.notifications.is_some(),
            Area::Enforcement => self.sanctions_enabled,
        } {
            Ok(())
        } else {
            Err(StaffError::NotFound)
        }
    }
}
/// The same composition used by the portal binary; admin supplies guards, support supplies services.
pub fn configured_staff_router(
    pool: PgPool,
) -> std::result::Result<axum::Router, Box<dyn std::error::Error>> {
    configured_staff_router_from(pool, &|key| std::env::var(key).ok())
}
/// [`configured_staff_router`] reading its configuration through `lookup`.
pub fn configured_staff_router_from(
    pool: PgPool,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> std::result::Result<axum::Router, Box<dyn std::error::Error>> {
    oteryn_admin::support::web::configured_router_from(
        pool.clone(),
        StaffSupport::configured_from(pool, lookup)?,
        lookup,
    )
}
impl GameSanctionIssuer for StaffSupport {
    fn profiles(&self) -> &[GameSanctionProfile] {
        &self.game_profiles
    }

    fn issue<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        context: CheckContext,
        request_key: Uuid,
        sanction: &'a GameSanction,
    ) -> std::pin::Pin<Box<dyn Future<Output = std::result::Result<(), StaffError>> + Send + 'a>>
    {
        Box::pin(async move {
            self.sanctions
                .staff_character_decision(
                    tx,
                    context,
                    (request_key, 1),
                    &Command::IssueGameSanction(sanction.clone()),
                )
                .await
                .map_err(enforcement_error)?;
            Ok(())
        })
    }
}

impl Backend for StaffSupport {
    fn supports_character_sanction_creation(&self) -> bool {
        self.sanctions_enabled && self.character_enabled
    }

    fn game_sanction_issuer(&self) -> Option<&dyn GameSanctionIssuer> {
        (self.sanctions_enabled && !self.game_profiles.is_empty()).then_some(self)
    }

    async fn prepare(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: oteryn_admin::rbac::CheckContext,
        id: Uuid,
        command: &Command,
    ) -> std::result::Result<(), StaffError> {
        let actor = context.account;
        self.available(command.area())?;
        let creating = matches!(
            command,
            Command::Sanction { create: true, .. }
                | Command::CharacterSanction { create: true, .. }
                | Command::IssueGameSanction(_)
        );
        let mut atlas_report = false;
        let owner: Uuid = match command {
            Command::Reply { .. } | Command::TicketStatus { .. } => {
                sqlx::query_scalar("SELECT account_id FROM tickets WHERE id=$1")
                    .bind(id)
                    .fetch_optional(&mut **tx)
                    .await
                    .map_err(|_| StaffError::Unavailable)?
                    .ok_or(StaffError::NotFound)?
            }
            Command::Moderate { .. } => {
                let (owner, report_type): (Uuid, String) = sqlx::query_as(
                    "SELECT q.reporter_account_id,q.report_type FROM support_report_queue q LEFT JOIN player_reports p ON p.id=q.id AND q.report_type<>'atlas' WHERE q.id=$1 AND ($2 OR p.forum_post_id IS NOT NULL)",
                )
                .bind(id)
                .bind(self.reports_enabled)
                .fetch_optional(&mut **tx)
                .await
                .map_err(|_| StaffError::Unavailable)?
                .ok_or(StaffError::NotFound)?;
                atlas_report = report_type == "atlas";
                owner
            }
            Command::Sanction {
                create: true,
                target,
                ..
            }
            | Command::CharacterSanction {
                create: true,
                target,
                ..
            } => *target,
            Command::IssueGameSanction(sanction) => sanction.target,
            _ => sqlx::query_scalar(
                "SELECT account_id FROM support_staff_sanction_queue WHERE id=$1",
            )
            .bind(id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(|_| StaffError::Unavailable)?
            .ok_or(StaffError::NotFound)?,
        };
        let auth = oteryn_admin::rbac::Authorizer::new(
            self.pool.clone(),
            oteryn_admin::web::PortalIdentity::configured(self.pool.clone()),
        );
        let resource_query = match command {
            Command::Reply { .. } | Command::TicketStatus { .. } => {
                "SELECT id FROM tickets WHERE id=$1 FOR UPDATE"
            }
            Command::Moderate { .. } if atlas_report => {
                "SELECT id FROM atlas_map_reports WHERE id=$1 FOR UPDATE"
            }
            Command::Moderate { .. } => "SELECT id FROM player_reports WHERE id=$1 FOR UPDATE",
            _ if creating => "SELECT id FROM sanctions WHERE false AND id=$1 FOR UPDATE",
            _ => "SELECT id FROM sanctions WHERE id=$1 FOR UPDATE",
        };
        let enforcement = matches!(command.area(), Area::Enforcement);
        oteryn_admin::rbac::authorize_mutation_with_resources(
            tx,
            &[actor, owner],
            move |connection| {
                Box::pin(async move {
                    if creating {
                        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 107))")
                            .bind(id).execute(&mut *connection).await?;
                    }
                    sqlx::query(resource_query)
                        .bind(id)
                        .execute(&mut *connection)
                        .await?;
                    if enforcement {
                        sqlx::query("SELECT id FROM support_enforcement_decisions WHERE id=$1 FOR UPDATE")
                            .bind(id).execute(&mut *connection).await?;
                        sqlx::query("SELECT sanction_id FROM support_appeal_workflows WHERE sanction_id=$1 AND owner_id=$2 FOR UPDATE")
                            .bind(id).bind(owner).execute(connection).await?;
                    }
                    Ok(())
                })
            },
            &auth,
            context,
            &[
                oteryn_admin::rbac::Permission::Access,
                command.area().permission(),
            ],
        )
        .await
        .map_err(|error| match error {
            oteryn_admin::rbac::Error::Storage(_) => StaffError::Unavailable,
            _ => StaffError::Denied,
        })?;
        Ok(())
    }

    async fn list(&self, area: Area, page: u32) -> std::result::Result<Vec<Record>, StaffError> {
        self.available(area)?;
        let query = match area {
            Area::Tickets => {
                "SELECT id,lock_version,subject,status,NULL::text FROM tickets ORDER BY last_message_at DESC,id DESC LIMIT 30 OFFSET $1"
            }
            Area::Reports => {
                "SELECT q.id,q.lock_version,q.target_reference,q.status,NULL::text FROM support_report_queue q LEFT JOIN player_reports p ON p.id=q.id AND q.report_type<>'atlas' WHERE ($2 OR p.forum_post_id IS NOT NULL) ORDER BY q.created_at DESC,q.id DESC LIMIT 30 OFFSET $1"
            }
            Area::Enforcement => {
                "SELECT id,lock_version,public_reason,status,appeal_status FROM support_staff_sanction_queue
                 ORDER BY COALESCE(appeal_status IN ('requested','reviewing'),false) DESC,created_at DESC,id DESC
                 LIMIT 30 OFFSET $1"
            }
        };
        let rows_query =
            sqlx::query_as(sqlx::AssertSqlSafe(query)).bind(i64::from(page.saturating_sub(1)) * 30);
        let rows_query = if area == Area::Reports {
            rows_query.bind(self.reports_enabled)
        } else {
            rows_query
        };
        let rows: Vec<(Uuid, i64, String, String, Option<String>)> = rows_query
            .fetch_all(&self.pool)
            .await
            .map_err(|_| StaffError::Unavailable)?;
        Ok(rows
            .into_iter()
            .map(|(id, version, title, status, appeal_status)| Record {
                id,
                version,
                title,
                status,
                appeal_status,
                messages: vec![],
                next_message: None,
                forum_post: None,
                enforcement: None,
            })
            .collect())
    }
    async fn load(
        &self,
        area: Area,
        id: Uuid,
        after: Option<Uuid>,
    ) -> std::result::Result<Record, StaffError> {
        self.available(area)?;
        if area == Area::Tickets {
            let tickets = self.tickets.as_ref().ok_or(StaffError::NotFound)?;
            let (t, messages) = tickets
                .show_page(id, true, id, after)
                .await
                .map_err(ticket_error)?;
            let next_message = (messages.len() == 50)
                .then(|| messages.last().map(|m| m.id))
                .flatten();
            return Ok(Record {
                next_message,
                forum_post: None,
                enforcement: None,
                id: t.id,
                version: t.lock_version,
                title: t.subject,
                status: t.status,
                appeal_status: None,
                messages: messages
                    .into_iter()
                    .map(|m| StaffMessage {
                        id: Some(m.id),
                        body: m.body,
                        internal: m.internal,
                    })
                    .collect(),
            });
        }
        let row = if area == Area::Reports {
            sqlx::query(
                "SELECT q.id,q.lock_version,q.target_reference AS title,q.status,q.evidence_summary AS public_message,q.public_outcome,q.moderator_notes AS private_message,NULL::text AS appeal_status,p.forum_post_id FROM support_report_queue q LEFT JOIN player_reports p ON p.id=q.id AND q.report_type<>'atlas' WHERE q.id=$1 AND ($2 OR p.forum_post_id IS NOT NULL)",
            )
            .bind(id)
            .bind(self.reports_enabled)
            .fetch_optional(&self.pool)
            .await
        } else {
            sqlx::query(
                "SELECT q.id,q.lock_version,q.public_reason AS title,q.status,q.message AS public_message,
                        q.outcome AS public_outcome,coalesce(d.moderator_notes,q.moderator_notes) AS private_message,
                        q.account_id,q.category,q.effective_at,q.expires_at,q.appeal_status,
                        q.character_id AS queue_character_id,q.profile AS queue_profile
                 FROM support_staff_sanction_queue q
                 LEFT JOIN support_enforcement_decisions d ON d.id=q.id WHERE q.id=$1",
            )
            .bind(id)
            .fetch_optional(&self.pool)
            .await
        }
        .map_err(|_| StaffError::Unavailable)?
        .ok_or(StaffError::NotFound)?;
        let enforcement = area == Area::Enforcement;
        let mut record = decode_record(&row, enforcement).map_err(|_| StaffError::Unavailable)?;
        if enforcement {
            append_legacy_character(&row, &mut record)?;
        }
        Ok(record)
    }

    async fn load_enforcement(
        &self,
        id: Uuid,
        _after: Option<Uuid>,
    ) -> std::result::Result<(Record, Option<CharacterEnforcement>), StaffError> {
        self.available(Area::Enforcement)?;
        let row = sqlx::query(
            "SELECT q.id,q.lock_version,coalesce(d.public_reason,q.public_reason) AS title,q.status,
                    q.message AS public_message,q.outcome AS public_outcome,
                    coalesce(d.moderator_notes,q.moderator_notes) AS private_message,
                    q.account_id,q.category,q.effective_at,q.expires_at,q.appeal_status,
                    q.character_id AS queue_character_id,q.profile AS queue_profile,
                    d.character_id,d.profile,d.local_only,d.command_revision,
                    c.operation_id,c.command_digest,r.receipt_revision,r.state,r.result_digest,r.result
             FROM support_staff_sanction_queue q
             LEFT JOIN support_enforcement_decisions d ON d.id=q.id
             LEFT JOIN LATERAL (
                 SELECT operation_id,command_digest FROM support_enforcement_commands
                 WHERE sanction_stream_id=d.id AND decision_revision=d.command_revision
                 ORDER BY position DESC LIMIT 1
             ) c ON true
             LEFT JOIN LATERAL (
                 SELECT receipt_revision,state,result_digest,result FROM support_enforcement_current_results
                 WHERE operation_id=c.operation_id
                 ORDER BY receipt_revision DESC LIMIT 1
             ) r ON true
             WHERE q.id=$1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| StaffError::Unavailable)?
        .ok_or(StaffError::NotFound)?;
        let mut record = decode_record(&row, true).map_err(|_| StaffError::Unavailable)?;
        let character = decode_character(&row, &self.game_profiles)?;
        if character.is_none() {
            append_legacy_character(&row, &mut record)?;
        }
        Ok((record, character))
    }

    async fn create_character_sanction(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: CheckContext,
        request_key: Uuid,
        command: &Command,
    ) -> std::result::Result<(Uuid, serde_json::Value, serde_json::Value), StaffError> {
        if !self.supports_character_sanction_creation() {
            return Err(StaffError::NotFound);
        }
        if !matches!(command, Command::CharacterSanction { create: true, .. }) {
            return Err(StaffError::Invalid);
        }
        self.sanctions
            .staff_character_decision(tx, context, (request_key, 1), command)
            .await
            .map_err(enforcement_error)
    }

    async fn apply(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        context: CheckContext,
        id: Uuid,
        version: i64,
        command: &Command,
    ) -> std::result::Result<(serde_json::Value, serde_json::Value), StaffError> {
        let actor = context.account;
        self.available(command.area())?;
        let notifications = self.notifications.as_ref().ok_or(StaffError::Unavailable)?;
        match command {
            Command::CharacterSanction { create: false, .. } => {
                if !self.character_enabled {
                    return Err(StaffError::NotFound);
                }
                let (_, before, after) = self
                    .sanctions
                    .staff_character_decision(tx, context, (id, version), command)
                    .await
                    .map_err(enforcement_error)?;
                Ok((before, after))
            }
            Command::Reply { body, .. } | Command::TicketStatus { status: body } => {
                let tickets = self.tickets.as_ref().ok_or(StaffError::NotFound)?;
                let change = match command {
                    Command::Reply { internal, .. } => Change::Reply {
                        body,
                        internal: *internal,
                    },
                    _ => Change::Status(body),
                };
                let (ticket, before_status) = tickets
                    .change_in(tx, actor, Some(context), (id, version), change, false)
                    .await
                    .map_err(ticket_error)?;
                Ok((
                    serde_json::json!({"lock_version":version,"status":before_status}),
                    serde_json::json!({"lock_version":ticket.lock_version,"status":ticket.status}),
                ))
            }
            Command::Moderate { .. } => {
                self.reports
                    .staff_apply(tx, actor, (id, version), command, notifications)
                    .await
            }
            _ => {
                if let Command::Appeal {
                    appeal_status,
                    appeal_outcome,
                } = command
                    && let Some((owner, before, after)) = self
                        .sanctions
                        .staff_apply_enforcement_appeal(
                            tx,
                            context,
                            (id, version),
                            appeal_status,
                            appeal_outcome,
                        )
                        .await
                        .map_err(enforcement_error)?
                {
                    notify(tx, notifications, owner, |locale| {
                        let locale = crate::reports::web::Locale::from(locale);
                        format!("{}: {}", locale.text(appeal_status), appeal_outcome.trim())
                    })
                    .await?;
                    return Ok((before, after));
                }
                self.sanctions
                    .staff_apply(tx, context, (id, version), command, notifications)
                    .await
            }
        }
    }
}
fn decode_record(
    row: &sqlx::postgres::PgRow,
    enforcement: bool,
) -> std::result::Result<Record, sqlx::Error> {
    let mut messages = vec![];
    for (column, internal) in [
        ("public_message", false),
        ("public_outcome", false),
        ("private_message", true),
    ] {
        if let Some(body) = row.try_get::<Option<String>, _>(column)? {
            messages.push(StaffMessage {
                id: None,
                body,
                internal,
            });
        }
    }
    Ok(Record {
        id: row.try_get("id")?,
        version: row.try_get("lock_version")?,
        title: row.try_get("title")?,
        status: row.try_get("status")?,
        appeal_status: row.try_get("appeal_status")?,
        messages,
        next_message: None,
        forum_post: if enforcement {
            None
        } else {
            row.try_get("forum_post_id")?
        },
        enforcement: if enforcement {
            Some(EnforcementDetails {
                target: row.try_get("account_id")?,
                category: row.try_get("category")?,
                effective_at: row.try_get("effective_at")?,
                expires_at: row.try_get("expires_at")?,
            })
        } else {
            None
        },
    })
}

fn append_legacy_character(
    row: &sqlx::postgres::PgRow,
    record: &mut Record,
) -> std::result::Result<(), StaffError> {
    let character_id: Option<Uuid> = row
        .try_get("queue_character_id")
        .map_err(|_| StaffError::Unavailable)?;
    let profile: Option<&str> = row
        .try_get("queue_profile")
        .map_err(|_| StaffError::Unavailable)?;
    if let (Some(character), Some(profile)) = (character_id, profile) {
        record.messages.push(StaffMessage {
            id: None,
            body: format!("{profile} · {character}"),
            internal: false,
        });
    }
    Ok(())
}

fn decode_character(
    row: &sqlx::postgres::PgRow,
    profiles: &[GameSanctionProfile],
) -> std::result::Result<Option<CharacterEnforcement>, StaffError> {
    let decode = || -> std::result::Result<_, sqlx::Error> {
        let Some(character_id) = row.try_get::<Option<Uuid>, _>("character_id")? else {
            return Ok(None);
        };
        let (profile, game_profile) = match row.try_get::<&str, _>("profile")? {
            "MUTE" => (EnforcementProfile::Mute, GameSanctionProfile::Mute),
            "JAIL" => (EnforcementProfile::Jail, GameSanctionProfile::Jail),
            _ => return Err(sqlx::Error::Protocol("unknown enforcement profile".into())),
        };
        let outcome = if row.try_get::<bool, _>("local_only")? {
            EnforcementOutcome::PlatformLocal
        } else {
            stored_result(row)?.map_or(
                EnforcementOutcome::Pending,
                EnforcementOutcome::StoredResult,
            )
        };
        Ok(Some(CharacterEnforcement {
            character_id,
            profile,
            outcome,
            can_mutate: row.try_get::<Option<i64>, _>("command_revision")?.is_none()
                || profiles.contains(&game_profile),
        }))
    };
    decode().map_err(|_| StaffError::Unavailable)
}

fn stored_result(
    row: &sqlx::postgres::PgRow,
) -> std::result::Result<Option<StoredEnforcementResult>, sqlx::Error> {
    use sha2::{Digest, Sha256};
    let Some(bytes) = row.try_get::<Option<Vec<u8>>, _>("result")? else {
        return Ok(None);
    };
    let decoded = serde_json::from_slice(&bytes)
        .ok()
        .and_then(|value| crate::sanctions::enforcement::Receipt::decode(&value).ok());
    let revision = row.try_get::<i32, _>("receipt_revision")?;
    let state = row.try_get::<&str, _>("state")?;
    let command_digest = row.try_get::<&str, _>("command_digest")?;
    let operation_id: Uuid = row.try_get("operation_id")?;
    let stream_id: Uuid = row.try_get("id")?;
    if !decoded.is_some_and(|receipt| {
        receipt.command_digest == command_digest
            && receipt.receipt_revision == revision
            && receipt.state == state
            && receipt.operation_id == operation_id
            && receipt.sanction_stream_id == stream_id
    }) {
        return Ok(None);
    }
    let digest = Sha256::digest(&bytes);
    if format!("{digest:x}") != row.try_get::<&str, _>("result_digest")? {
        return Ok(None);
    }
    let state = match state {
        "ACCEPTED_PENDING" => EnforcementResultState::AcceptedPending,
        "APPLIED" => EnforcementResultState::Applied,
        "REPLACED" => EnforcementResultState::Replaced,
        "REVOKED" => EnforcementResultState::Revoked,
        "EXPIRED" => EnforcementResultState::Expired,
        "REJECTED" => EnforcementResultState::Rejected,
        _ => return Ok(None),
    };
    Ok(u16::try_from(revision)
        .ok()
        .and_then(std::num::NonZeroU16::new)
        .map(|receipt_revision| StoredEnforcementResult {
            receipt_revision,
            state,
            result_digest: digest.into(),
        }))
}

fn enforcement_error(error: crate::sanctions::Error) -> StaffError {
    use crate::sanctions::Error;
    match error {
        Error::Disabled | Error::NotFound => StaffError::NotFound,
        Error::Denied | Error::Authorization(oteryn_admin::rbac::Error::Denied) => {
            StaffError::Denied
        }
        Error::Conflict | Error::RevisionExhausted => StaffError::Conflict,
        Error::InvalidInput => StaffError::Invalid,
        _ => StaffError::Unavailable,
    }
}

fn ticket_error(error: Error) -> StaffError {
    match error {
        Error::Invalid => StaffError::Invalid,
        Error::NotFound => StaffError::NotFound,
        Error::Denied => StaffError::Denied,
        Error::Conflict | Error::RequestKeyConflict => StaffError::Conflict,
        _ => StaffError::Unavailable,
    }
}

/// Support can decide reports from unverified accounts and sanctions on suspended
/// accounts. Unverified addresses receive portal notices only; verified recipients
/// retain the notification service's email preferences and transactional outbox.
pub(crate) async fn notify(
    tx: &mut Transaction<'_, Postgres>,
    notifications: &Notifications,
    recipient: Uuid,
    body: impl FnOnce(oteryn_notify::Locale) -> String,
) -> std::result::Result<(), StaffError> {
    let (email, locale, verified, status): (String, String, bool, String) = sqlx::query_as(
        "SELECT email,locale,email_verified_at IS NOT NULL,status FROM accounts WHERE id=$1",
    )
    .bind(recipient)
    .fetch_one(&mut **tx)
    .await
    .map_err(|_| StaffError::Unavailable)?;
    if !matches!(
        status.as_str(),
        "active" | "pending_verification" | "suspended" | "closed"
    ) {
        return Err(StaffError::Denied);
    }
    let locale = match locale.as_str() {
        "pl" => oteryn_notify::Locale::Pl,
        "en" => oteryn_notify::Locale::En,
        _ => return Err(StaffError::Denied),
    };
    let template = EmailTemplate::Support { body: body(locale) };
    if !verified || status == "closed" {
        let portal:bool=sqlx::query_scalar("SELECT coalesce((SELECT portal_enabled FROM account_notification_prefs WHERE account_id=$1 AND category='support'),true)").bind(recipient).fetch_one(&mut **tx).await.map_err(|_|StaffError::Unavailable)?;
        if portal {
            let rendered = template
                .render(locale)
                .map_err(|_| StaffError::Unavailable)?;
            sqlx::query("INSERT INTO notifications(account_id,category,subject,body) VALUES($1,'support',$2,$3)").bind(recipient).bind(rendered.subject).bind(rendered.text).execute(&mut **tx).await.map_err(|_|StaffError::Unavailable)?;
        }
    } else {
        let snapshot = Notifications {
            pool: notifications.pool.clone(),
            unsubscribe: notifications.unsubscribe.clone(),
            accounts: Arc::new(Recipient {
                id: recipient,
                account: oteryn_notify::Account { email, locale },
            }),
        };
        snapshot
            .enqueue(tx, recipient, &template)
            .await
            .map_err(|_| StaffError::Unavailable)?;
    }
    Ok(())
}
struct Recipient {
    id: Uuid,
    account: oteryn_notify::Account,
}
impl std::fmt::Debug for Recipient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SupportRecipient([redacted])")
    }
}
impl oteryn_notify::AccountState for Recipient {
    fn active_verified(
        &self,
        id: Uuid,
    ) -> oteryn_notify::NotifyFuture<'_, Option<oteryn_notify::Account>> {
        Box::pin(async move { Ok((id == self.id).then(|| self.account.clone())) })
    }
}
