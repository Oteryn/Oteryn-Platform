//! Production staff queue adapter. Domain writes share the admin authorization/audit transaction.
use super::*;
use oteryn_admin::support::{
    Area, Backend, CharacterEnforcement, Command, Details, EnforcementDetails, Error as StaffError,
    GameSanctionIssuer, Message as StaffMessage, Record, TicketFilter,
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
    issuer: Option<crate::sanctions::enforcement::StaffIssuer>,
}
#[derive(sqlx::FromRow)]
struct QueueRow {
    id: Uuid,
    lock_version: i64,
    title: String,
    status: String,
    appeal_status: Option<String>,
    atlas: bool,
    world_version_id: Option<Uuid>,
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
        let enforcement_profiles = if enforcement.reader_enabled {
            enforcement.profiles
        } else {
            Default::default()
        };
        Ok(Self {
            reports: crate::reports::Reports::new(
                pool.clone(),
                crate::reports::Policy {
                    enabled: reports_enabled,
                    pending_limit,
                    unjustified_limit,
                },
            )
            .with_enforcement_profiles(enforcement_profiles),
            sanctions: crate::sanctions::Service::new(
                pool.clone(),
                crate::sanctions::Features {
                    sanctions: sanctions_enabled,
                    game_access: false,
                },
            )
            .with_enforcement_profiles(enforcement_profiles)
            .with_staff_enforcement(enforcement),
            pool,
            tickets,
            notifications,
            reports_enabled,
            sanctions_enabled,
            issuer: None,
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
/// Mount the player workflow together with its configured staff decision surface.
pub fn configured_support_router(
    pool: PgPool,
    origin: &str,
) -> std::result::Result<axum::Router, Box<dyn std::error::Error>> {
    configured_support_router_from(pool, origin, &|key| std::env::var(key).ok())
}

/// The staff game-sanction form and submissions require a positive
/// `PORTAL_GAME_ENFORCEMENT_POLICY_REVISION` in addition to qualified profiles.
pub fn configured_support_router_with_enforcement(
    pool: PgPool,
    origin: &str,
    profiles: crate::sanctions::enforcement::Profiles,
) -> std::result::Result<axum::Router, Box<dyn std::error::Error>> {
    compose_support_router(pool, origin, &|key| std::env::var(key).ok(), Some(profiles))
}

pub(crate) fn configured_support_router_from(
    pool: PgPool,
    origin: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> std::result::Result<axum::Router, Box<dyn std::error::Error>> {
    compose_support_router(pool, origin, lookup, None)
}

pub(super) fn compose_support_router(
    pool: PgPool,
    origin: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
    profiles: Option<crate::sanctions::enforcement::Profiles>,
) -> std::result::Result<axum::Router, Box<dyn std::error::Error>> {
    let mut staff = StaffSupport::configured_from(pool.clone(), lookup)?;
    staff.issuer =
        profiles
            .zip(staff.notifications.clone())
            .and_then(|(profiles, notifications)| {
                crate::sanctions::enforcement::StaffIssuer::configured_from(
                    pool.clone(),
                    profiles,
                    notifications,
                    lookup,
                )
            });
    let submissions = staff.available(Area::Enforcement).is_ok()
        && oteryn_identity::mfa::challenge_enabled(lookup)
        && oteryn_identity::mfa::Mfa::configured_from(pool.clone(), lookup).is_ok();
    let routes = oteryn_admin::support::web::configured_router_from(pool.clone(), staff, lookup)?;
    Ok(routes.merge(crate::appeals::panel_web::router(pool, origin, submissions)))
}

impl Backend for StaffSupport {
    fn legacy_character_creation_available(&self) -> bool {
        false
    }

    fn game_sanction_issuer(&self) -> Option<&dyn GameSanctionIssuer> {
        self.issuer
            .as_ref()
            .map(|issuer| issuer as &dyn GameSanctionIssuer)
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
        let mut atlas_report = false;
        let owner: Uuid = match command {
            Command::Reply { .. } | Command::TicketStatus { .. } | Command::AssignTicket { .. } => {
                sqlx::query_scalar("SELECT account_id FROM tickets WHERE id=$1")
                    .bind(id)
                    .fetch_optional(&mut **tx)
                    .await
                    .map_err(|_| StaffError::Unavailable)?
                    .ok_or(StaffError::NotFound)?
            }
            Command::Moderate { .. }
            | Command::VerifyReportTarget { .. }
            | Command::LinkSanction { .. } => {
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
            } => *target,
            Command::ApplySanction { target, .. } => *target,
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
            Command::Reply { .. } | Command::TicketStatus { .. } | Command::AssignTicket { .. } => {
                "SELECT id FROM tickets WHERE id=$1 FOR UPDATE"
            }
            Command::Moderate { .. } if atlas_report => {
                "SELECT id FROM atlas_map_reports WHERE id=$1 FOR UPDATE"
            }
            Command::Moderate { .. }
            | Command::VerifyReportTarget { .. }
            | Command::LinkSanction { .. } => {
                "SELECT id FROM player_reports WHERE id=$1 FOR UPDATE"
            }
            Command::Sanction { create: true, .. } | Command::ApplySanction { .. } => {
                "SELECT id FROM sanctions WHERE false AND id=$1 FOR UPDATE"
            }
            _ => "SELECT id FROM sanctions WHERE id=$1 FOR UPDATE",
        };
        let enforcement = matches!(command.area(), Area::Enforcement);
        let game_issuance = matches!(command, Command::IssueGameSanction(_));
        let mut accounts = vec![actor, owner];
        if let Command::AssignTicket {
            assignee: Some(assignee),
        } = command
        {
            accounts.push(*assignee);
        }
        if let Command::VerifyReportTarget { target } = command {
            accounts.push(*target);
        }
        let linked_sanction = if let Command::LinkSanction { sanction, .. } = command {
            let decision = self.reports.report_sanction(tx, *sanction).await?;
            accounts.push(decision.account_id);
            Some((*sanction, decision))
        } else {
            None
        };
        oteryn_admin::rbac::authorize_mutation_with_resources(
            tx,
            &accounts,
            move |connection| {
                Box::pin(async move {
                    if game_issuance {
                        crate::sanctions::enforcement::lock_ownership(connection).await
                            .map_err(|_| sqlx::Error::Protocol("Game enforcement ownership unavailable".into()))?;
                    }
                    sqlx::query(resource_query)
                        .bind(id)
                        .execute(&mut *connection)
                        .await?;
                    if let Some((id, sanction)) = linked_sanction {
                        sanction.lock(connection, id).await?;
                    }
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
            command.permissions(),
        )
        .await
        .map_err(|error| match error {
            oteryn_admin::rbac::Error::Storage(sqlx::Error::RowNotFound) => StaffError::NotFound,
            oteryn_admin::rbac::Error::Storage(_) => StaffError::Unavailable,
            _ => StaffError::Denied,
        })?;
        Ok(())
    }

    async fn list(&self, area: Area, page: u32) -> std::result::Result<Vec<Record>, StaffError> {
        self.list_filtered(area, page, &TicketFilter::default())
            .await
    }

    async fn list_filtered(
        &self,
        area: Area,
        page: u32,
        filter: &TicketFilter,
    ) -> std::result::Result<Vec<Record>, StaffError> {
        self.available(area)?;
        let query = match area {
            Area::Tickets => {
                "SELECT id,lock_version,subject AS title,status,NULL::text AS appeal_status,false AS atlas,NULL::uuid AS world_version_id FROM tickets WHERE ($2 = '' OR status=$2) AND ($3 = '' OR category=$3) ORDER BY last_message_at DESC,id DESC LIMIT 30 OFFSET $1"
            }
            Area::Reports => {
                "SELECT q.id,q.lock_version,q.target_reference AS title,q.status,NULL::text AS appeal_status,q.report_type='atlas' AS atlas,q.world_version_id FROM support_report_queue q LEFT JOIN player_reports p ON p.id=q.id AND q.report_type<>'atlas' WHERE ($2 OR p.forum_post_id IS NOT NULL) ORDER BY q.created_at DESC,q.id DESC LIMIT 30 OFFSET $1"
            }
            Area::Enforcement => {
                "SELECT id,lock_version,public_reason AS title,status,appeal_status,false AS atlas,NULL::uuid AS world_version_id FROM support_staff_sanction_queue
                 ORDER BY COALESCE(appeal_status IN ('requested','reviewing'),false) DESC,created_at DESC,id DESC
                 LIMIT 30 OFFSET $1"
            }
        };
        let rows_query =
            sqlx::query_as(sqlx::AssertSqlSafe(query)).bind(i64::from(page.saturating_sub(1)) * 30);
        let rows_query = match area {
            Area::Reports => rows_query.bind(self.reports_enabled),
            Area::Tickets => rows_query.bind(&filter.status).bind(&filter.category),
            Area::Enforcement => rows_query,
        };
        let rows: Vec<QueueRow> = rows_query
            .fetch_all(&self.pool)
            .await
            .map_err(|_| StaffError::Unavailable)?;
        Ok(rows
            .into_iter()
            .map(|row| Record {
                atlas_publication: row.atlas.then(|| row.world_version_id.into()),
                id: row.id,
                version: row.lock_version,
                title: row.title,
                status: row.status,
                appeal_status: row.appeal_status,
                messages: vec![],
                next_message: None,
                forum_post: None,
                enforcement: None,
            })
            .collect())
    }
    async fn details(
        &self,
        area: Area,
        record: &Record,
    ) -> std::result::Result<Details, StaffError> {
        self.available(area)?;
        let query = match area {
            Area::Tickets => {
                "SELECT assigned_to,NULL::uuid,false FROM tickets WHERE id=$1 AND lock_version=$2"
            }
            Area::Reports => {
                "SELECT coalesce(p.sanction_id,p.enforcement_decision_id),p.verified_target_account_id,q.report_type='player'
                 FROM support_report_queue q LEFT JOIN player_reports p ON p.id=q.id AND q.report_type<>'atlas'
                 WHERE q.id=$1 AND q.lock_version=$2"
            }
            Area::Enforcement => return Ok(Details::default()),
        };
        let (reference, verified_target, player_report): (Option<Uuid>, Option<Uuid>, bool) =
            sqlx::query_as(query)
                .bind(record.id)
                .bind(record.version)
                .fetch_optional(&self.pool)
                .await
                .map_err(|_| StaffError::Unavailable)?
                .ok_or(StaffError::Conflict)?;
        Ok(match area {
            Area::Tickets => Details {
                assigned_to: reference,
                ..Details::default()
            },
            _ => Details {
                linked_sanction: reference,
                verified_target,
                player_report,
                ..Details::default()
            },
        })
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
                atlas_publication: None,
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
        let query = match area {
            Area::Reports => {
                "SELECT q.id,q.lock_version,q.target_reference AS title,q.status,q.evidence_summary AS public_message,q.public_outcome,q.moderator_notes AS private_message,NULL::text AS appeal_status,p.forum_post_id,q.report_type,q.world_version_id FROM support_report_queue q LEFT JOIN player_reports p ON p.id=q.id AND q.report_type<>'atlas' WHERE q.id=$1 AND ($2 OR p.forum_post_id IS NOT NULL)"
            }
            _ => {
                "SELECT id,lock_version,public_reason AS title,status,message AS public_message,outcome AS public_outcome,
                    moderator_notes AS private_message,account_id,category,effective_at,expires_at,appeal_status,character_id,profile
                 FROM support_staff_sanction_queue WHERE id=$1"
            }
        };
        let row_query = sqlx::query(sqlx::AssertSqlSafe(query)).bind(id);
        let row_query = if area == Area::Reports {
            row_query.bind(self.reports_enabled)
        } else {
            row_query
        };
        let row = row_query
            .fetch_optional(&self.pool)
            .await
            .map_err(|_| StaffError::Unavailable)?
            .ok_or(StaffError::NotFound)?;
        let decode = || -> std::result::Result<Record, sqlx::Error> {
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
            let enforcement = if area == Area::Enforcement {
                if let (Some(character), Some(profile)) = (
                    row.try_get::<Option<Uuid>, _>("character_id")?,
                    row.try_get::<Option<String>, _>("profile")?,
                ) {
                    messages.push(StaffMessage {
                        id: None,
                        body: format!("{profile} · {character}"),
                        internal: false,
                    });
                }
                Some(EnforcementDetails {
                    target: row.try_get("account_id")?,
                    category: row.try_get("category")?,
                    effective_at: row.try_get("effective_at")?,
                    expires_at: row.try_get("expires_at")?,
                })
            } else {
                None
            };
            Ok(Record {
                enforcement,
                id: row.try_get("id")?,
                version: row.try_get("lock_version")?,
                title: row.try_get("title")?,
                atlas_publication: if area == Area::Reports
                    && row.try_get::<String, _>("report_type")? == "atlas"
                {
                    Some(row.try_get::<Option<Uuid>, _>("world_version_id")?.into())
                } else {
                    None
                },
                status: row.try_get("status")?,
                appeal_status: row.try_get("appeal_status")?,
                messages,
                next_message: None,
                forum_post: if area == Area::Reports {
                    row.try_get("forum_post_id")?
                } else {
                    None
                },
            })
        };
        decode().map_err(|_| StaffError::Unavailable)
    }
    async fn load_enforcement(
        &self,
        id: Uuid,
        after: Option<Uuid>,
    ) -> std::result::Result<(Record, Option<CharacterEnforcement>), StaffError> {
        let record = self.load(Area::Enforcement, id, after).await?;
        let state =
            crate::sanctions::enforcement::staff_appeal_state(&self.pool, id, record.version)
                .await?;
        Ok((record, state))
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
            Command::AssignTicket { assignee } => {
                let (status, current, before): (String, i64, Option<Uuid>) = sqlx::query_as(
                    "SELECT status,lock_version,assigned_to FROM tickets WHERE id=$1 FOR UPDATE",
                )
                .bind(id)
                .fetch_optional(&mut **tx)
                .await
                .map_err(|_| StaffError::Unavailable)?
                .ok_or(StaffError::NotFound)?;
                if current != version {
                    return Err(StaffError::Conflict);
                }
                command.transition(&status)?;
                let assignee = assignee.unwrap_or(actor);
                if before == Some(assignee) {
                    return Err(StaffError::Conflict);
                }
                let next: i64 = sqlx::query_scalar(
                    "UPDATE tickets SET lock_version=lock_version+1,updated_at=clock_timestamp(),assigned_to=$2
                     WHERE id=$1 RETURNING lock_version",
                )
                .bind(id)
                .bind(assignee)
                .fetch_one(&mut **tx)
                .await
                .map_err(|_| StaffError::Unavailable)?;
                Ok((
                    serde_json::json!({"lock_version":version,"assigned_to":before}),
                    serde_json::json!({"lock_version":next,"assigned_to":assignee}),
                ))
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
                let (ticket, before_status, message_id) = tickets
                    .change_in(
                        tx,
                        actor,
                        Some(context),
                        (id, version),
                        change,
                        MutationSource::Queue,
                    )
                    .await
                    .map_err(ticket_error)?;
                Ok((
                    serde_json::json!({"lock_version":version,"status":before_status}),
                    ticket.audit_change(message_id),
                ))
            }
            Command::Moderate { .. }
            | Command::VerifyReportTarget { .. }
            | Command::LinkSanction { .. } => {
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
                let translated = match command {
                    Command::ApplySanction {
                        target,
                        category,
                        public_reason,
                        moderator_notes,
                        duration_hours,
                    } => {
                        let now: i64 = sqlx::query_scalar(
                            "SELECT floor(extract(epoch FROM clock_timestamp()))::bigint",
                        )
                        .fetch_one(&mut **tx)
                        .await
                        .map_err(|_| StaffError::Unavailable)?;
                        Some(Command::Sanction {
                            create: true,
                            status: "active".into(),
                            target: *target,
                            category: category.clone(),
                            public_reason: public_reason.clone(),
                            moderator_notes: moderator_notes.clone(),
                            effective_at: now,
                            expires_at: Some(now + duration_hours * 3600),
                        })
                    }
                    _ => None,
                };
                let applied_duration = translated.is_some();
                let command = translated.as_ref().unwrap_or(command);
                let (before, mut after) = self
                    .sanctions
                    .staff_apply(tx, context, (id, version), command, notifications)
                    .await?;
                if applied_duration {
                    after["reason_sha256"] = after["public_reason_sha256"].clone();
                }
                Ok((before, after))
            }
        }
    }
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
        Error::StaleVersion => StaffError::StaleTicketVersion,
        Error::StateConflict => StaffError::TicketStateConflict,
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
