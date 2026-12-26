//! Production staff queue adapter. Domain writes share the admin authorization/audit transaction.
use super::*;
use oteryn_admin::support::{
    Area, Backend, CharacterEnforcement, Command, Details, EnforcementDetails, EnforcementProfile,
    Error as StaffError, GameSanction, GameSanctionIssuer, GameSanctionProfile,
    Message as StaffMessage, Record, ReportDetails, TicketFilter,
};
use oteryn_notify::EmailTemplate;
use sqlx::Row;
use std::{future::Future, pin::Pin};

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
    issuance_profiles: Vec<GameSanctionProfile>,
    policy_revision: Option<i64>,
    legacy_character_creation: bool,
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
        Self::configured_for_exchange(pool, lookup, false)
    }

    fn configured_for_exchange(
        pool: PgPool,
        lookup: &dyn Fn(&str) -> Option<String>,
        game_exchange_available: bool,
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
        let legacy_character_creation =
            lookup("PORTAL_STAFF_ENFORCEMENT_POLICY_REVISION").is_some();
        let policy_revision = crate::sanctions::enforcement::configured_policy_revision(lookup);
        let issuance_profiles = if sanctions_enabled
            && game_exchange_available
            && policy_revision.is_some()
            && enforcement.reader_enabled
            && enforcement.results_enabled
        {
            use crate::sanctions::enforcement::Profile;
            [
                (Profile::Mute, GameSanctionProfile::Mute),
                (Profile::Jail, GameSanctionProfile::Jail),
            ]
            .into_iter()
            .filter_map(|(profile, form)| enforcement.profiles.enabled(profile).then_some(form))
            .collect()
        } else {
            Vec::new()
        };
        let notification_config = || {
            oteryn_notify::Unsubscribe::new(
                lookup("OTERYN_NOTIFY_UNSUBSCRIBE_KEY")
                    .ok_or("missing unsubscribe key")?
                    .into_bytes(),
                lookup("OTERYN_NOTIFY_UNSUBSCRIBE_URL").ok_or("missing unsubscribe url")?,
            )
            .map_err(|_| "invalid notification configuration")
        };
        let unsubscribe = if tickets_enabled || reports_enabled {
            Some(notification_config()?)
        } else if sanctions_enabled {
            // Enforcement reads and portal-only notices work without mail settings.
            // A write that owes email still refuses inside its transaction.
            notification_config().ok()
        } else {
            None
        };
        let notifications = unsubscribe.map(|unsubscribe| {
            Arc::new(Notifications {
                pool: pool.clone(),
                accounts: Arc::new(web::NotifyAccounts(pool.clone())),
                unsubscribe,
            })
        });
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
            ),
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
            issuance_profiles,
            policy_revision,
            legacy_character_creation,
        })
    }
    fn available(&self, area: Area) -> std::result::Result<(), StaffError> {
        if match area {
            Area::Tickets => self.tickets.is_some(),
            Area::Reports => {
                self.reports_enabled || self.sanctions_enabled || self.tickets.is_some()
            }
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
    game_exchange_available: bool,
) -> std::result::Result<axum::Router, Box<dyn std::error::Error>> {
    configured_staff_router_from(
        pool,
        &|key| std::env::var(key).ok(),
        game_exchange_available,
    )
}
/// [`configured_staff_router`] reading its configuration through `lookup`.
pub fn configured_staff_router_from(
    pool: PgPool,
    lookup: &dyn Fn(&str) -> Option<String>,
    game_exchange_available: bool,
) -> std::result::Result<axum::Router, Box<dyn std::error::Error>> {
    oteryn_admin::support::web::configured_router_from(
        pool.clone(),
        StaffSupport::configured_for_exchange(pool, lookup, game_exchange_available)?,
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
    use crate::sanctions::enforcement::Profile;

    let game_available = profiles.enabled(Profile::Mute) || profiles.enabled(Profile::Jail);
    compose_support_router(
        pool,
        origin,
        &|key| match key {
            "PORTAL_GAME_ENFORCEMENT_ENABLED" if !game_available => None,
            _ => std::env::var(key).ok(),
        },
        Some(profiles),
    )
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
    let mut settings = crate::sanctions::enforcement::Settings::from_lookup(lookup);
    let qualified = if settings.reader_enabled && settings.results_enabled {
        settings.profiles.intersection(profiles.unwrap_or_default())
    } else {
        Default::default()
    };
    settings.profiles = qualified;

    let mut staff = StaffSupport::configured_from(pool.clone(), lookup)?;
    staff.sanctions = staff
        .sanctions
        .with_enforcement_profiles(qualified)
        .with_staff_enforcement(settings);
    staff.issuer = staff.notifications.clone().and_then(|notifications| {
        crate::sanctions::enforcement::StaffIssuer::configured_from(
            pool.clone(),
            qualified,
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

impl GameSanctionIssuer for StaffSupport {
    fn profiles(&self) -> &[GameSanctionProfile] {
        &self.issuance_profiles
    }

    fn issue<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        context: CheckContext,
        request_key: Uuid,
        sanction: &'a GameSanction,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<(), StaffError>> + Send + 'a>> {
        Box::pin(async move {
            let policy_revision = self.policy_revision.ok_or(StaffError::NotFound)?;
            if !self.issuance_profiles.contains(&sanction.profile) {
                return Err(StaffError::NotFound);
            }
            if self
                .sanctions
                .issue_staff_character(tx, context, request_key, sanction, policy_revision, true)
                .await
                .map_err(crate::sanctions::staff_error)?
            {
                self.notify_sanction(tx, sanction).await?;
            }
            Ok(())
        })
    }
}

impl Backend for StaffSupport {
    fn game_sanction_issuer(&self) -> Option<&dyn GameSanctionIssuer> {
        self.issuer
            .as_ref()
            .map(|issuer| issuer as &dyn GameSanctionIssuer)
            .or_else(|| {
                (!self.issuance_profiles.is_empty()).then_some(self as &dyn GameSanctionIssuer)
            })
    }

    fn character_sanction_creation(&self) -> bool {
        self.sanctions_enabled && self.legacy_character_creation && self.policy_revision.is_some()
    }

    fn retained_character_revocation(&self) -> bool {
        true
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
            Command::Reply { .. }
            | Command::TicketStatus { .. }
            | Command::TicketPriority { .. }
            | Command::AssignTicket { .. } => {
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
                    "SELECT q.reporter_account_id,q.report_type FROM support_report_queue q LEFT JOIN player_reports p ON p.id=q.id AND q.report_type<>'atlas' WHERE q.id=$1 AND ($2 OR q.report_type='atlas' OR p.forum_post_id IS NOT NULL)",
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
            Command::Reply { .. }
            | Command::TicketStatus { .. }
            | Command::TicketPriority { .. }
            | Command::AssignTicket { .. } => "SELECT id FROM tickets WHERE id=$1 FOR UPDATE",
            Command::Moderate { .. } if atlas_report => {
                "SELECT id FROM atlas_map_reports WHERE id=$1 FOR UPDATE"
            }
            Command::Moderate { .. }
            | Command::VerifyReportTarget { .. }
            | Command::LinkSanction { .. } => {
                "SELECT id FROM player_reports WHERE id=$1 FOR UPDATE"
            }
            Command::CharacterSanction { create: true, .. } | Command::IssueGameSanction(_) => {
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
        // Restore dispositions take the restore fence before account and RBAC
        // locks. An accepted appeal can correct a published command under that
        // fence, so it takes the fence before locking accounts here.
        if let Command::Appeal { appeal_status, .. } = command
            && appeal_status == "accepted"
        {
            let published: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM support_enforcement_decisions
                 WHERE id=$1 AND command_revision IS NOT NULL)",
            )
            .bind(id)
            .fetch_one(&mut **tx)
            .await
            .map_err(|_| StaffError::Unavailable)?;
            if published {
                crate::sanctions::enforcement::lock_restore(tx, false)
                    .await
                    .map_err(|_| StaffError::Unavailable)?;
            }
        }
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
        if !filter.valid() {
            return Err(StaffError::Invalid);
        }
        let query = match area {
            Area::Tickets => {
                "SELECT id,lock_version,subject,status,NULL::text FROM tickets WHERE ($2 = '' OR status=$2) AND ($3 = '' OR category=$3)
                 AND ($4='' OR priority=$4) AND ($5='' OR ($5='unassigned' AND assigned_to IS NULL) OR assigned_to=$8)
                 AND created_at <= now()-make_interval(days => $6)
                 AND ($7='' OR id::text=lower($7) OR account_id::text=lower($7) OR strpos(lower(subject),lower($7))>0 OR EXISTS (SELECT FROM accounts a WHERE a.id=tickets.account_id AND lower(a.email::text)=lower($7)))
                 ORDER BY CASE priority WHEN 'urgent' THEN 0 WHEN 'high' THEN 1 WHEN 'normal' THEN 2 ELSE 3 END,staff_wait_since ASC NULLS LAST,created_at,id LIMIT 30 OFFSET $1"
            }
            Area::Reports => {
                "SELECT q.id,q.lock_version,q.target_reference,q.status,NULL::text FROM support_report_queue q LEFT JOIN player_reports p ON p.id=q.id AND q.report_type<>'atlas' WHERE ($2 OR q.report_type='atlas' OR p.forum_post_id IS NOT NULL) ORDER BY q.created_at DESC,q.id DESC LIMIT 30 OFFSET $1"
            }
            Area::Enforcement => {
                "SELECT q.id,q.lock_version,q.public_reason,
                        CASE WHEN s.withdrawn THEN 'withdrawn'
                             WHEN q.status='active' AND s.enforcement_profile IS NULL
                                  AND s.expires_at<=statement_timestamp() THEN 'expired'
                             ELSE q.status END, q.appeal_status
                 FROM support_staff_sanction_queue q
                 LEFT JOIN sanctions s ON s.id=q.id
                 ORDER BY COALESCE(q.appeal_status IN ('requested','reviewing'),false) DESC,q.created_at DESC,q.id DESC
                 LIMIT 30 OFFSET $1"
            }
        };
        let rows_query =
            sqlx::query_as(sqlx::AssertSqlSafe(query)).bind(i64::from(page.saturating_sub(1)) * 30);
        let rows_query = match area {
            Area::Reports => rows_query.bind(self.reports_enabled),
            Area::Tickets => rows_query
                .bind(&filter.status)
                .bind(&filter.category)
                .bind(&filter.priority)
                .bind(&filter.assignee)
                .bind(filter.age.parse::<i32>().unwrap_or_default())
                .bind(filter.q.trim())
                .bind(filter.assignee.parse::<Uuid>().ok()),
            Area::Enforcement => rows_query,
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
                report: None,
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
                "SELECT assigned_to,NULL::uuid,false,priority FROM tickets WHERE id=$1 AND lock_version=$2"
            }
            Area::Reports => {
                "SELECT coalesce(p.sanction_id,p.enforcement_decision_id,p.registered_sanction_id),p.verified_target_account_id,q.report_type='player',NULL::text
                 FROM support_report_queue q LEFT JOIN player_reports p ON p.id=q.id AND q.report_type<>'atlas'
                 WHERE q.id=$1 AND q.lock_version=$2"
            }
            Area::Enforcement => return Ok(Details::default()),
        };
        let (reference, verified_target, player_report, priority): (
            Option<Uuid>,
            Option<Uuid>,
            bool,
            Option<String>,
        ) = sqlx::query_as(query)
            .bind(record.id)
            .bind(record.version)
            .fetch_optional(&self.pool)
            .await
            .map_err(|_| StaffError::Unavailable)?
            .ok_or(StaffError::Conflict)?;
        Ok(match area {
            Area::Tickets => Details {
                assigned_to: reference,
                priority,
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
        let (mut record, character) = self.load_record(area, id, after, true).await?;
        if let Some(character) = character {
            record.messages.push(StaffMessage {
                id: None,
                body: format!(
                    "{} · {}",
                    character.profile.as_str(),
                    character.character_id
                ),
                internal: false,
            });
        }
        Ok(record)
    }
    async fn load_enforcement(
        &self,
        id: Uuid,
        after: Option<Uuid>,
    ) -> std::result::Result<(Record, Option<CharacterEnforcement>), StaffError> {
        self.load_record(Area::Enforcement, id, after, false).await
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
        let notifications = self.notifications.as_deref();
        match command {
            Command::TicketPriority { priority } => {
                let (before, status, current): (String, String, i64) = sqlx::query_as(
                    "SELECT priority,status,lock_version FROM tickets WHERE id=$1 FOR UPDATE",
                )
                .bind(id)
                .fetch_optional(&mut **tx)
                .await
                .map_err(|_| StaffError::Unavailable)?
                .ok_or(StaffError::NotFound)?;
                if current != version {
                    return Err(StaffError::StaleTicketVersion);
                }
                command.transition(&status)?;
                if &before == priority {
                    return Err(StaffError::Conflict);
                }
                let next: i64 = sqlx::query_scalar(
                    "UPDATE tickets SET priority=$2,lock_version=lock_version+1,updated_at=clock_timestamp()
                     WHERE id=$1 RETURNING lock_version",
                )
                .bind(id)
                .bind(priority)
                .fetch_one(&mut **tx)
                .await
                .map_err(|_| StaffError::Unavailable)?;
                Ok((
                    serde_json::json!({"lock_version":version,"priority":before}),
                    serde_json::json!({"lock_version":next,"priority":priority}),
                ))
            }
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
                        (actor, Some(context)),
                        (id, version),
                        change,
                        MutationSource::Queue,
                        None,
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
            Command::CharacterSanction {
                create: true,
                target,
                character_id,
                profile,
                reason_code: Some(reason_code),
                public_reason,
                moderator_notes,
                effective_at,
                expires_at,
                ..
            } => {
                if !self.character_sanction_creation() {
                    return Err(StaffError::NotFound);
                }
                let policy_revision = self.policy_revision.ok_or(StaffError::NotFound)?;
                let sanction = GameSanction {
                    profile: match profile {
                        EnforcementProfile::Mute => GameSanctionProfile::Mute,
                        EnforcementProfile::Jail => GameSanctionProfile::Jail,
                    },
                    target: *target,
                    character: *character_id,
                    reason_code: *reason_code,
                    public_reason: public_reason.clone(),
                    moderator_notes: moderator_notes.clone(),
                    effective_at: *effective_at,
                    expires_at: *expires_at,
                };
                if self
                    .sanctions
                    .issue_staff_character(tx, context, id, &sanction, policy_revision, false)
                    .await
                    .map_err(crate::sanctions::staff_error)?
                {
                    self.notify_sanction(tx, &sanction).await?;
                }
                Ok((
                    serde_json::Value::Null,
                    serde_json::json!({"profile": profile.as_str()}),
                ))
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
                        .map_err(crate::sanctions::staff_error)?
                {
                    notify(tx, notifications, owner, |locale| {
                        crate::appeals::decision_notice(locale, appeal_status, appeal_outcome)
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
impl StaffSupport {
    async fn load_record(
        &self,
        area: Area,
        id: Uuid,
        after: Option<Uuid>,
        use_queue_title: bool,
    ) -> std::result::Result<(Record, Option<CharacterEnforcement>), StaffError> {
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
            return Ok((
                Record {
                    next_message,
                    forum_post: None,
                    report: None,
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
                },
                None,
            ));
        }
        let query = match area {
            Area::Reports => {
                "SELECT q.id,q.lock_version,q.target_reference AS title,q.status,q.evidence_summary AS public_message,q.public_outcome,q.moderator_notes AS private_message,NULL::text AS appeal_status,p.forum_post_id,q.category,a.world_version_id FROM support_report_queue q LEFT JOIN player_reports p ON p.id=q.id AND q.report_type<>'atlas' LEFT JOIN atlas_map_reports a ON a.id=q.id AND q.report_type='atlas' WHERE q.id=$1 AND ($2 OR q.report_type='atlas' OR p.forum_post_id IS NOT NULL)"
            }
            _ => {
                "SELECT q.id,q.lock_version,coalesce(d.public_reason,q.public_reason) AS title,
                    q.public_reason AS queue_title,
                    CASE WHEN EXISTS (SELECT FROM sanctions s WHERE s.id=q.id AND s.withdrawn)
                         THEN 'withdrawn'
                         WHEN q.status='active' AND q.expires_at<=extract(epoch FROM statement_timestamp())
                         THEN 'expired' ELSE q.status END AS status,
                    q.message AS public_message,q.outcome AS public_outcome,
                    coalesce(d.moderator_notes,q.moderator_notes) AS private_message,
                    q.account_id,coalesce(q.profile,q.category) AS category,q.effective_at,q.expires_at,q.appeal_status,
                    EXISTS (SELECT FROM sanctions s WHERE s.id=q.id AND s.enforcement_profile IS NULL) AS account_sanction
                 FROM support_staff_sanction_queue q
                 LEFT JOIN support_enforcement_decisions d ON d.id=q.id
                 WHERE q.id=$1"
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
        let character = if area == Area::Enforcement {
            let version = row
                .try_get("lock_version")
                .map_err(|_| StaffError::Unavailable)?;
            crate::sanctions::enforcement::staff_appeal_state(
                &self.pool,
                id,
                version,
                self.sanctions.staff_enforcement,
            )
            .await?
        } else {
            None
        };
        let decode = || -> std::result::Result<_, sqlx::Error> {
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
                Some(EnforcementDetails {
                    account_sanction: row.try_get("account_sanction")?,
                    target: row.try_get("account_id")?,
                    category: row.try_get("category")?,
                    effective_at: row.try_get("effective_at")?,
                    expires_at: row.try_get("expires_at")?,
                })
            } else {
                None
            };
            Ok((
                Record {
                    enforcement,
                    report: if area == Area::Reports {
                        Some(ReportDetails {
                            category: row.try_get("category")?,
                            map_publication: row.try_get("world_version_id")?,
                        })
                    } else {
                        None
                    },
                    id: row.try_get("id")?,
                    version: row.try_get("lock_version")?,
                    title: row.try_get(if area == Area::Enforcement && use_queue_title {
                        "queue_title"
                    } else {
                        "title"
                    })?,
                    status: row.try_get("status")?,
                    appeal_status: row.try_get("appeal_status")?,
                    messages,
                    next_message: None,
                    forum_post: if area == Area::Reports {
                        row.try_get("forum_post_id")?
                    } else {
                        None
                    },
                },
                character,
            ))
        };
        decode().map_err(|_| StaffError::Unavailable)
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
impl StaffSupport {
    async fn notify_sanction(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        sanction: &GameSanction,
    ) -> std::result::Result<(), StaffError> {
        notify(
            tx,
            self.notifications.as_deref(),
            sanction.target,
            |locale| {
                format!(
                    "{}: {}",
                    crate::reports::web::Locale::from(locale).text("active"),
                    sanction.public_reason.trim()
                )
            },
        )
        .await
    }
}

pub(crate) async fn notify(
    tx: &mut Transaction<'_, Postgres>,
    notifications: Option<&Notifications>,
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
    let locale = notification_locale(&locale)?;
    let template = EmailTemplate::Support { body: body(locale) };
    let email_eligible = verified && status != "closed";
    if !email_eligible || notifications.is_none() {
        let (email, portal) = sqlx::query_as(
            "SELECT email_enabled,portal_enabled FROM account_notification_prefs
             WHERE account_id=$1 AND category='support'",
        )
        .bind(recipient)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|_| StaffError::Unavailable)?
        .unwrap_or((false, true));
        if email_eligible && email {
            return Err(StaffError::Unavailable);
        }
        if portal {
            let rendered = template
                .render(locale)
                .map_err(|_| StaffError::Unavailable)?;
            sqlx::query("INSERT INTO notifications(account_id,category,subject,body) VALUES($1,'support',$2,$3)").bind(recipient).bind(rendered.subject).bind(rendered.text).execute(&mut **tx).await.map_err(|_|StaffError::Unavailable)?;
        }
    } else {
        let notifications = notifications.ok_or(StaffError::Unavailable)?;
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
pub(super) fn notification_locale(
    locale: &str,
) -> std::result::Result<oteryn_notify::Locale, StaffError> {
    match locale {
        "pl" => Ok(oteryn_notify::Locale::Pl),
        "en" => Ok(oteryn_notify::Locale::En),
        _ => Err(StaffError::Denied),
    }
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
