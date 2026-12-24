//! The signup transaction owns the account and its first create command: v2, or v3
//! on a World that leaves the vocation to the game.
use oteryn_characters::{
    commands::{CREATE, ISSUER, Sex, Vocation, policy::IN_GAME},
    create_web::{Settings, World, canonicalize},
};
use oteryn_identity::{
    abuse,
    accounts::{AccountId, Accounts, normalize_email},
    consents::ConsentConfig,
    password,
    register::{Error as IdentityError, Registration},
    verify,
};
use oteryn_internal_api::canonical::{self, Value};
use serde::Deserialize;
use sqlx::{PgConnection, PgPool, types::time::OffsetDateTime};
use std::net::IpAddr;

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Fields {
    pub character_name: String,
    pub world: String,
    pub sex: String,
    pub vocation: String,
}

pub(super) struct Selection {
    name: String,
    world: AccountId,
    sex: Sex,
    vocation: Option<Vocation>,
}

impl Fields {
    pub fn selection(&self, worlds: &[World]) -> Option<Selection> {
        let id = AccountId::parse_str(&self.world).ok()?;
        let world = worlds.iter().find(|option| option.id == id)?;
        let vocation = if world.vocation_in_game {
            matches!(self.vocation.as_str(), "" | IN_GAME).then_some(None)?
        } else {
            Some(Vocation::parse(&self.vocation).ok()?)
        };
        Some(Selection {
            name: canonicalize(&self.character_name).ok()?,
            world: id,
            sex: Sex::parse(&self.sex).ok()?,
            vocation,
        })
    }
}

pub(super) enum Error {
    InvalidCharacter,
    Unavailable,
    Backend,
}

impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self::Backend
    }
}

impl From<IdentityError> for Error {
    fn from(error: IdentityError) -> Self {
        match error {
            IdentityError::Closed | IdentityError::LegalUnavailable => Self::Unavailable,
            IdentityError::Backend(_) => Self::Backend,
        }
    }
}

pub(super) async fn register(
    pool: &PgPool,
    input: Registration,
    config: &ConsentConfig,
    locale: &str,
    ip: IpAddr,
    (settings, character): (&Settings, Selection),
    (session, native_target): (&crate::session::BrowserSession, Option<&str>),
) -> Result<(), Error> {
    abuse::check_password(pool, &input.password)
        .await
        .map_err(|error| match error {
            abuse::Error::Disabled => IdentityError::Closed,
            _ => IdentityError::Backend(sqlx::Error::Protocol(
                "registration protection refused".into(),
            )),
        })?;
    let hash = password::hash_blocking(input.password)
        .await
        .map_err(sqlx::Error::from)?;

    let mut tx = pool.begin().await?;
    let open: bool = sqlx::query_scalar(
        "SELECT enabled FROM registration_abuse_policy WHERE singleton FOR SHARE",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !open {
        return Err(IdentityError::Closed.into());
    }
    config
        .check_publication(&mut *tx, locale)
        .await
        .map_err(|_| IdentityError::LegalUnavailable)?;

    let reserved: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM reserved_names WHERE name=lower($1) AND expires_at>clock_timestamp())",
    )
    .bind(&character.name)
    .fetch_one(&mut *tx)
    .await?;
    if reserved {
        return Err(Error::InvalidCharacter);
    }
    let account = Accounts::create(&mut tx, &input.email, &hash, locale).await?;

    // Use the command issuer's transaction lock and capacity check for both
    // address paths. An unavailable command queue must not disclose account existence.
    sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
        .execute(&mut *tx)
        .await?;
    // Match Commands::issue_in. Retired creates stay pending for receipt reconciliation.
    let pending: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM character_commands WHERE state='PENDING'
           AND (command<>'CreateCharacter' OR intent_json ~ '^\{"contract_version":[23],')"#,
    )
    .fetch_one(&mut *tx)
    .await?;
    if pending >= i64::from(settings.commands.max_pending) {
        return Err(Error::Unavailable);
    }

    if let Some(account) = account {
        // check_publication holds the editorial rows through commit. The consent
        // foreign key binds each accepted version to its immutable snapshot.
        let recorded = sqlx::query(
            "INSERT INTO account_consents
                 (account_id,document_kind,document_version,ip,legal_page_id,legal_locale)
             SELECT $1,doc.kind,e.legal_version,$3::text::inet,e.page_id,e.locale
             FROM (VALUES ('terms','terms-of-service'),('privacy','privacy-policy')) doc(kind,slug)
             JOIN pages p ON p.slug=doc.slug
             JOIN editorial_pages e ON e.page_id=p.id AND e.locale=$2",
        )
        .bind(account.id)
        .bind(locale)
        .bind(ip.to_string())
        .execute(&mut *tx)
        .await?;
        if recorded.rows_affected() != 2 {
            return Err(IdentityError::LegalUnavailable.into());
        }
        verify::issue(&mut tx, account.id, locale).await?;
        session
            .record_native_signup(&mut tx, account.id, native_target)
            .await?;
        enqueue(
            &mut tx,
            account.id,
            character,
            settings.commands.ttl_seconds,
        )
        .await?;
    } else {
        let email = normalize_email(&input.email);
        let id: Option<AccountId> = sqlx::query_scalar(
            "SELECT id FROM accounts
             WHERE lower(email)=$1 AND status IN ('active','pending_verification','suspended')
             FOR UPDATE",
        )
        .bind(&email)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(id) = id {
            let payload =
                serde_json::json!({"account_id":id,"locale":locale,"email":email}).to_string();
            oteryn_db::outbox::enqueue(
                &mut tx,
                "email.account_exists",
                &payload,
                &AccountId::now_v7().to_string(),
                OffsetDateTime::now_utc(),
                5,
            )
            .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

// The base issuer's in-transaction API is crate-private. Keep this adapter
// local to new-account issuance and use the existing command stream and codec.
pub(super) async fn enqueue(
    conn: &mut PgConnection,
    account: AccountId,
    character: Selection,
    ttl_seconds: u16,
) -> Result<(), Error> {
    let operation = AccountId::now_v7();
    // Only the winner of the address claim reaches this point. The persisted
    // account ID identifies its single signup decision across form resubmissions.
    let key = format!("signup-create:{account}");
    let text = |s: &str| Value::String(s.into());
    let mut binding = vec![
        ("account_id".into(), text(&account.to_string())),
        ("target_world_id".into(), text(&character.world.to_string())),
        ("requested_name".into(), text(&character.name)),
        ("requested_sex".into(), text(character.sex.wire())),
    ];
    if let Some(vocation) = character.vocation {
        binding.push(("requested_vocation".into(), text(vocation.wire())));
    }
    let version = if character.vocation.is_some() { 2 } else { 3 };
    let binding_json = encode(Value::Object(binding.clone()))?;
    let (revision, issued): (i64, i64) = sqlx::query_as(
        "INSERT INTO character_commands
             (id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json)
         VALUES ($1,$2,$3,$4,$2,$5,'')
         RETURNING source_revision,floor(extract(epoch FROM clock_timestamp()))::bigint",
    )
    .bind(operation)
    .bind(account)
    .bind(key)
    .bind(CREATE)
    .bind(binding_json)
    .fetch_one(&mut *conn)
    .await?;
    let behind: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM character_commands WHERE source_revision>$1)",
    )
    .bind(revision)
    .fetch_one(&mut *conn)
    .await?;
    let expires = issued
        .checked_add(i64::from(ttl_seconds))
        .ok_or(Error::Unavailable)?;
    if behind || revision <= 0 || issued <= 0 {
        return Err(Error::Unavailable);
    }

    let mut intent = vec![
        ("contract_version".into(), Value::Unsigned(version)),
        ("command".into(), text(CREATE)),
        ("variant".into(), text("PLATFORM_USER_CREATE")),
        ("issuer_authority".into(), text(ISSUER)),
        ("issuer_decision_id".into(), text(&account.to_string())),
        ("source_revision".into(), text(&revision.to_string())),
        ("operation_id".into(), text(&operation.to_string())),
    ];
    intent.extend(binding);
    intent.extend([
        ("issued_at_source".into(), text(&issued.to_string())),
        ("expires_at_source".into(), text(&expires.to_string())),
        ("audience".into(), text("OTERYN_GAME_CHARACTER_AUTHORITY")),
    ]);
    sqlx::query("UPDATE character_commands SET intent_json=$2 WHERE id=$1")
        .bind(operation)
        .bind(encode(Value::Object(intent))?)
        .execute(conn)
        .await?;
    Ok(())
}

fn encode(value: Value) -> Result<String, Error> {
    String::from_utf8(canonical::encode(&value).map_err(|_| Error::Unavailable)?)
        .map_err(|_| Error::Unavailable)
}
