use super::super::staff::{Expiry, StaffInput};
use super::*;

#[path = "correction_commands_tests.rs"]
mod correction;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Fixture {
    db: crate::control::tests::Database,
    service: Commands,
    store: Store,
    owner: Uuid,
    world: Uuid,
    character: Uuid,
    namelock_ledger: bool,
    /// Whether the agent names the ledger entry of a placement.
    ledger: std::sync::atomic::AtomicBool,
}

fn staff_reason() -> Action {
    Action::Confirm(signer::Reason {
        code: "RULE_BREAK".into(),
        text: "Verified report".into(),
        ticket_ref: Some("CASE-42".into()),
    })
}

fn validity() -> signer::Validity {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    signer::Validity {
        not_before: now - 60,
        not_after: now + 3600,
    }
}

fn binding(
    world: Uuid,
) -> Result<crate::control_http::AgentBinding, oteryn_internal_api::guard::ConfigError> {
    Ok(crate::control_http::AgentBinding {
        allowed_worlds: vec![world.to_string()],
        ..test_binding()?
    })
}

fn names() -> Vec<String> {
    catalog::STAFF_OPERATIONS
        .iter()
        .map(|op| op.name.to_owned())
        .collect()
}

fn ban(expiry: Expiry) -> StaffInput {
    StaffInput {
        expiry: Some(expiry),
        evidence_refs: vec!["case:42".into()],
        ..StaffInput::default()
    }
}

impl Fixture {
    async fn open() -> Result<Self, Box<dyn std::error::Error>> {
        Self::open_with(names()).await
    }

    async fn open_with(operations: Vec<String>) -> Result<Self, Box<dyn std::error::Error>> {
        let db = crate::control::tests::Database::open()
            .await
            .ok_or("PostgreSQL required")?;
        let pool = db.pool.clone();
        sqlx::query(
            "INSERT INTO role_permissions(role_id,permission)
             SELECT id,p FROM roles, unnest(ARRAY['game.sanction.write','game.sanction.ban','game.player.read']) p
             WHERE key='game_operator' ON CONFLICT DO NOTHING",
        )
        .execute(&pool)
        .await?;
        let owner: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
             VALUES($1,'test-only','active',clock_timestamp(),'en') RETURNING id",
        )
        .bind(format!("{}@example.invalid", Uuid::now_v7()))
        .fetch_one(&pool)
        .await?;
        let (world, character) = (Uuid::now_v7(), Uuid::now_v7());
        sqlx::query("INSERT INTO account_character_snapshots
            (account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest)
            VALUES ($1,'game','1','1',0,decode(repeat('00',32),'hex'))")
            .bind(owner).execute(&pool).await?;
        sqlx::query(
            "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
            VALUES ($1,$2,$3,'Test Character','AVAILABLE')",
        )
        .bind(owner)
        .bind(character)
        .bind(world)
        .execute(&pool)
        .await?;
        sqlx::query("INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,
            from_projection_revision,to_projection_revision,projection_epoch,recovery_generation)
            VALUES ($1,$2,$3,1,1,1,1,1)")
            .bind(character).bind(owner).bind(world).execute(&pool).await?;
        let mut keys = signer::KeyRing::new(true);
        keys.add(signer::AdminKey::new(
            "platform-admin-signer-1".into(),
            ed25519_dalek::SigningKey::from_bytes(&[7; 32]),
            validity(),
        )?)?;
        let store = Store::new(pool.clone(), Config { enabled: true })
            .with_phase2_allowlist(Phase2Allowlist::new(operations.clone())?);
        let service = Commands::new(
            pool.clone(),
            store.clone(),
            Some((std::sync::Arc::new(keys), "platform-admin-signer-1".into())),
            true,
        )
        .with_agent_bindings(vec![binding(world)?]);
        store
            .register_agent(&AgentHello {
                agent_id: "agent-a".into(),
                build: "phase2".into(),
                catalog_digest: vec![1; 32],
                advertised_operations: operations
                    .into_iter()
                    .map(|operation| AdvertisedOperation {
                        operation,
                        operation_version: 1,
                        kind: Kind::Command,
                    })
                    .collect(),
                served_worlds: vec![world.to_string()],
                served_nodes: vec![],
                owner_epoch: 1,
            })
            .await?;
        let fixture = Self {
            db,
            service,
            store,
            owner,
            world,
            character,
            namelock_ledger: false,
            ledger: true.into(),
        };
        fixture.refresh().await?;
        Ok(fixture)
    }

    /// Portfolio authority is live for 30 seconds only.
    async fn refresh(&self) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='game',
            complete_through=floor(extract(epoch FROM clock_timestamp()))::bigint,
            observed_at=floor(extract(epoch FROM clock_timestamp()))::bigint WHERE id=1")
            .execute(&self.db.pool).await?;
        Ok(())
    }

    async fn preview(
        &self,
        actor: CheckContext,
        operation: &str,
        input: &StaffInput,
    ) -> Result<Uuid, CommandError> {
        self.refresh().await?;
        self.service
            .preview_staff(
                actor,
                operation,
                &self.world.to_string(),
                &self.character.to_string(),
                input,
            )
            .await
    }

    async fn staff(&self, seed: u8) -> Result<CheckContext, CommandError> {
        let actor = staff(&self.db.pool, seed, true).await?;
        record_test_totp(&self.db.pool, actor).await?;
        Ok(actor)
    }

    /// The agent claims one signed request.
    async fn claim(&self, id: Uuid) -> TestResult {
        self.store.heartbeat("agent-a", 1).await?;
        let batch = self
            .store
            .claim_channel(
                "agent-a",
                1,
                32,
                ChannelDelivery {
                    worlds: &[self.world.to_string()],
                    nodes: &[],
                    validity: validity(),
                },
            )
            .await?;
        assert!(batch.iter().any(|request| request.request_id == id));
        Ok(())
    }

    /// The agent posts a signed success with this result or dry-run preview.
    async fn post(
        &self,
        id: Uuid,
        result: Value,
        preview: Value,
    ) -> Result<axum::http::StatusCode, Box<dyn std::error::Error>> {
        self.post_as(id, "succeeded", Value::Null, result, preview)
            .await
    }

    /// The agent posts a signed Game refusal.
    async fn refuse(
        &self,
        id: Uuid,
        code: &str,
    ) -> Result<axum::http::StatusCode, Box<dyn std::error::Error>> {
        let error = json!({"code": code, "message": "refused", "retryable": false});
        self.post_as(id, "rejected", error, Value::Null, Value::Null)
            .await
    }

    async fn post_as(
        &self,
        id: Uuid,
        status: &str,
        error: Value,
        result: Value,
        preview: Value,
    ) -> Result<axum::http::StatusCode, Box<dyn std::error::Error>> {
        let request = self.store.get(id).await?.ok_or(Error::NotFound)?;
        // A dry run states the Game revision it was computed on.
        let revision = (request.dry_run && error.is_null()).then_some("rev-1");
        // Game worked inside the execution window, however late the receipt is.
        let completed =
            OffsetDateTime::now_utc().min(request.expires_at - Duration::milliseconds(1));
        let ledger = ((request.operation == catalog::PLACEMENT
            || (request.operation == "staff.namelock" && self.namelock_ledger))
            && error.is_null())
        .then(|| self.ledger.load(std::sync::atomic::Ordering::SeqCst))
        .filter(|named| *named)
        .map(|_| "ledger-1");
        let receipt = crate::control_http::tests::sign_envelope(json!({
            "request_id": id, "admin_operation_id": request.admin_operation_id,
            "status": status, "error": error, "result": result,
            "dry_run_preview": preview, "game_ledger_id": ledger, "audit_event_ids": [],
            "effective_revision": revision, "progress": null,
            "completed_at": stamp(completed)?,
            "agent_id": "agent-a", "agent_build": "phase2", "signature": "",
        }));
        let app = crate::control_http::router_with_phase2(
            self.db.pool.clone(),
            true,
            vec![binding(self.world)?],
            self.store.phase2().clone(),
        )?;
        let response = crate::control_http::tests::post(app, "results", receipt, true).await;
        Ok(response.status())
    }

    async fn receipt(
        &self,
        id: Uuid,
        enforcement: &str,
    ) -> Result<axum::http::StatusCode, Box<dyn std::error::Error>> {
        let params = self.service.intent(id).await?.params;
        let result = json!({
            "sanction_id": params["sanction_id"],
            "sanction_revision": params["sanction_revision"],
            "enforcement": enforcement,
        });
        self.post(id, result, Value::Null).await
    }

    async fn answer(&self, id: Uuid) -> TestResult {
        self.claim(id).await?;
        assert_eq!(self.receipt(id, "applied").await?, 200);
        Ok(())
    }

    /// Requester confirms, Game previews, a second person approves.
    async fn approve(
        &self,
        requester: CheckContext,
        approver: CheckContext,
        id: Uuid,
    ) -> TestResult {
        self.refresh().await?;
        advance_test(&self.service, requester, id, staff_reason()).await?;
        assert!(self.store.get(id).await?.is_none(), "waits for approval");
        assert!(matches!(
            advance_test(&self.service, requester, id, Action::Approve).await,
            Err(CommandError::Store(Error::SelfApproval))
        ));
        let preview = self
            .service
            .initial_preview_id(id, None)
            .await?
            .ok_or(Error::NotFound)?;
        self.claim(preview).await?;
        let digest = json!({"digest": "preview-digest", "effects": []});
        assert_eq!(self.post(preview, Value::Null, digest).await?, 200);
        self.refresh().await?;
        advance_test(&self.service, approver, id, Action::Approve).await?;
        Ok(())
    }

    async fn bans(&self) -> Result<Vec<staff::Liftable>, CommandError> {
        let bans = self.service.liftable_bans(self.world, self.character, None);
        Ok(bans.await?.shown)
    }

    async fn revision(&self) -> Result<i64, sqlx::Error> {
        Ok(
            sqlx::query_scalar(
                "SELECT revision FROM support_sanction_counters WHERE account_id=$1",
            )
            .bind(self.owner)
            .fetch_optional(&self.db.pool)
            .await?
            .unwrap_or(0),
        )
    }

    async fn owner_status(&self, status: &str) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE accounts SET status=$2 WHERE id=$1")
            .bind(self.owner)
            .bind(status)
            .execute(&self.db.pool)
            .await?;
        Ok(())
    }

    /// The staff account itself owns the character.
    async fn give_character(&self, account: Uuid) -> Result<(), sqlx::Error> {
        for table in [
            "account_character_snapshots",
            "account_characters",
            "pd_ownership_baselines",
        ] {
            let sql = if table == "account_character_snapshots" {
                "INSERT INTO account_character_snapshots
                 (account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest)
                 SELECT $2,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest
                 FROM account_character_snapshots WHERE account_id=$1".to_owned()
            } else {
                format!("UPDATE {table} SET account_id=$2 WHERE account_id=$1")
            };
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(self.owner)
                .bind(account)
                .execute(&self.db.pool)
                .await?;
        }
        Ok(())
    }

    async fn status(&self, id: Uuid) -> Result<Status, Error> {
        Ok(self.store.get(id).await?.ok_or(Error::NotFound)?.status)
    }

    async fn audits(
        &self,
        action: &str,
        id: Option<Uuid>,
    ) -> Result<Vec<(Value, Value)>, sqlx::Error> {
        sqlx::query_as(
            "SELECT before,after FROM audit_log WHERE action=$1 AND ($2::uuid IS NULL OR request_id=$2)
             ORDER BY id",
        )
        .bind(action)
        .bind(id)
        .fetch_all(&self.db.pool)
        .await
    }
}

#[tokio::test]
async fn postgres_staff_commands_reach_a_signed_game_receipt() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let (requester, approver) = (f.staff(61).await?, f.staff(62).await?);

    // R1 and R2 run on the requester's confirmation alone.
    for (operation, risk, input) in [
        ("staff.warning", "R1", StaffInput::default()),
        ("staff.notation", "R1", StaffInput::default()),
        ("staff.namelock", "R2", ban(Expiry::Permanent)),
    ] {
        let id = f.preview(requester, operation, &input).await?;
        assert!(f.store.get(id).await?.is_none(), "{operation} preview only");
        advance_test(&f.service, requester, id, staff_reason()).await?;
        let request = f.store.get(id).await?.ok_or(Error::NotFound)?;
        assert_eq!(request.operation, operation);
        assert_eq!(request.target.account_ref, Some(f.owner.to_string()));
        assert_eq!(request.target.character_id, Some(f.character.to_string()));
        let admitted = f.audits("console.command.staff_admitted", Some(id)).await?;
        assert_eq!(admitted.len(), 1);
        assert_eq!(admitted[0].1["risk"], risk);
        let numbered = f.audits("console.command.staff_numbered", Some(id)).await?;
        assert_eq!(numbered.len(), 1);
        assert_eq!(
            numbered[0].0["sanction_revision"].as_i64().map(|v| v + 1),
            numbered[0].1["sanction_revision"].as_i64()
        );
        assert_eq!(
            request.params["sanction_revision"],
            numbered[0].1["sanction_revision"]
        );
        assert_eq!(
            f.audits("console.command.staff_dispatched", Some(id))
                .await?
                .len(),
            1
        );
        f.answer(id).await?;
        assert_eq!(f.status(id).await?, Status::Succeeded, "{operation}");
    }

    // R3 and R4 need a second person and the Game preview.
    let temporary = f
        .preview(requester, "staff.ban", &ban(Expiry::Minutes(60)))
        .await?;
    f.approve(requester, approver, temporary).await?;
    let request = f.store.get(temporary).await?.ok_or(Error::NotFound)?;
    assert!(
        request.params.get("preview_digest").is_none(),
        "R3 has no digest"
    );
    assert!(request.params["expires_at"].is_string());
    // `pending` is not success.
    f.claim(temporary).await?;
    assert_ne!(f.receipt(temporary, "pending").await?, 200);
    assert_ne!(f.status(temporary).await?, Status::Succeeded);
    assert_eq!(f.receipt(temporary, "applied").await?, 200);
    assert_eq!(f.status(temporary).await?, Status::Succeeded);

    let permanent = f
        .preview(requester, "staff.ban", &ban(Expiry::Permanent))
        .await?;
    f.approve(requester, approver, permanent).await?;
    let request = f.store.get(permanent).await?.ok_or(Error::NotFound)?;
    assert_eq!(request.params["preview_digest"], "preview-digest");
    assert_eq!(request.params["expires_at"], Value::Null);
    let dispatched = f
        .audits("console.command.staff_dispatched", Some(permanent))
        .await?;
    assert_eq!(dispatched[0].1["risk"], "R4");
    assert_eq!(dispatched[0].1["approver"], json!(approver.account));
    f.answer(permanent).await?;
    assert_eq!(f.status(permanent).await?, Status::Succeeded);

    // Unban names the earlier ban and removes it from the candidates.
    let bans = f.bans().await?;
    assert_eq!(bans.len(), 2);
    let sanction: Uuid = bans[0].sanction_id.parse()?;
    let lift = StaffInput {
        sanction: Some(sanction),
        ..StaffInput::default()
    };
    let unban = f.preview(requester, "staff.unban", &lift).await?;
    f.approve(requester, approver, unban).await?;
    f.answer(unban).await?;
    assert_eq!(f.status(unban).await?, Status::Succeeded);
    let bans = f.bans().await?;
    assert_eq!(bans.len(), 1);
    assert_ne!(bans[0].sanction_id, sanction.to_string());
    assert!(matches!(
        f.preview(requester, "staff.unban", &lift).await,
        Err(CommandError::Store(Error::InvalidInput))
    ));
    f.db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_staff_commands_refuse_and_audit() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let pool = &f.db.pool;
    let requester = f.staff(63).await?;

    // Bad input: expiry, sanction and evidence rules differ by operation.
    for (operation, input) in [
        ("staff.ban", StaffInput::default()),
        ("staff.ban", ban(Expiry::Minutes(29))),
        ("staff.namelock", ban(Expiry::Minutes(0))),
        ("staff.ban", ban(Expiry::Minutes(staff::MAX_MINUTES + 1))),
        ("staff.warning", ban(Expiry::Permanent)),
        ("staff.unban", StaffInput::default()),
        (
            "staff.unban",
            StaffInput {
                sanction: Some(Uuid::now_v7()),
                ..StaffInput::default()
            },
        ),
        (
            "staff.notation",
            StaffInput {
                evidence_refs: vec!["a b".into()],
                ..StaffInput::default()
            },
        ),
        (
            "staff.notation",
            StaffInput {
                evidence_refs: vec!["a".into(); 33],
                ..StaffInput::default()
            },
        ),
        ("staff.notation", StaffInput::refused()),
    ] {
        assert!(
            matches!(
                f.preview(requester, operation, &input).await,
                Err(CommandError::Store(Error::InvalidInput))
            ),
            "{operation} {input:?}"
        );
    }
    let refused = f.audits("console.command.staff_refused", None).await?;
    assert_eq!(refused.len(), 10);
    assert!(
        refused
            .iter()
            .all(|(_, after)| after["reason"] == "invalid_input")
    );

    // The generic paths never admit a staff operation, whatever the target.
    for target in [
        Target {
            account_ref: Some(f.owner.to_string()),
            ..Target::default()
        },
        Target {
            world_id: Some(f.world.to_string()),
            character_id: Some(f.character.to_string()),
            account_ref: Some(f.owner.to_string()),
            node_id: None,
        },
    ] {
        assert!(matches!(
            f.service
                .preview(
                    requester,
                    "staff.warning",
                    target,
                    r#"{"sanction_id":"x","sanction_revision":1,"evidence_refs":[]}"#
                )
                .await,
            Err(CommandError::Store(Error::Disabled))
        ));
    }

    // Wrong world, unknown character and stale ownership authority.
    let warning = StaffInput::default();
    f.refresh().await?;
    assert!(matches!(
        f.service
            .preview_staff(
                requester,
                "staff.warning",
                &Uuid::now_v7().to_string(),
                &f.character.to_string(),
                &warning
            )
            .await,
        Err(CommandError::Unavailable(
            "commands-staff-owner-unavailable"
        ))
    ));
    assert!(matches!(
        f.service
            .preview_staff(
                requester,
                "staff.warning",
                &f.world.to_string(),
                &Uuid::now_v7().to_string(),
                &warning
            )
            .await,
        Err(CommandError::Store(Error::NotFound))
    ));
    sqlx::query(
        "UPDATE account_character_feed SET complete_through=complete_through-120 WHERE id=1",
    )
    .execute(pool)
    .await?;
    assert!(matches!(
        f.service
            .preview_staff(
                requester,
                "staff.warning",
                &f.world.to_string(),
                &f.character.to_string(),
                &warning
            )
            .await,
        Err(CommandError::Unavailable(
            "commands-staff-owner-unavailable"
        ))
    ));

    // A ticket is mandatory; a newer confirmed decision supersedes a waiting one.
    let first = f
        .preview(requester, "staff.ban", &ban(Expiry::Permanent))
        .await?;
    let without_ticket = Action::Confirm(signer::Reason {
        code: "RULE_BREAK".into(),
        text: "Verified report".into(),
        ticket_ref: None,
    });
    assert!(matches!(
        advance_test(&f.service, requester, first, without_ticket).await,
        Err(CommandError::Store(Error::InvalidInput))
    ));
    let second = f.preview(requester, "staff.warning", &warning).await?;
    advance_test(&f.service, requester, first, staff_reason()).await?;
    let dry_run = f
        .service
        .initial_preview_id(first, None)
        .await?
        .ok_or(Error::NotFound)?;
    f.claim(dry_run).await?;
    let digest = json!({"digest": "preview-digest", "effects": []});
    assert_eq!(f.post(dry_run, Value::Null, digest).await?, 200);
    advance_test(&f.service, requester, second, staff_reason()).await?;
    let approver = f.staff(65).await?;
    f.refresh().await?;
    assert!(matches!(
        advance_test(&f.service, approver, first, Action::Approve).await,
        Err(CommandError::Superseded)
    ));
    assert!(f.store.get(first).await?.is_none());
    let refused = f
        .audits("console.command.staff_refused", Some(first))
        .await?;
    assert_eq!(refused.len(), 2);
    assert_eq!(
        refused[1].1,
        json!({"operation":"staff.ban","stage":"approve","reason":"superseded"})
    );

    // Ten admissions a minute for one actor; another actor is unaffected.
    for _ in 2..10 {
        f.preview(requester, "staff.warning", &warning).await?;
    }
    assert!(matches!(
        f.preview(requester, "staff.warning", &warning).await,
        Err(CommandError::RateLimited)
    ));
    let other = f.staff(64).await?;
    f.preview(other, "staff.warning", &warning).await?;

    // Each permission is checked on its own.
    sqlx::query(
        "DELETE FROM role_permissions WHERE permission='game.sanction.ban'
        AND role_id=(SELECT id FROM roles WHERE key='game_operator')",
    )
    .execute(pool)
    .await?;
    assert!(matches!(
        f.preview(other, "staff.ban", &ban(Expiry::Permanent)).await,
        Err(CommandError::Authorization(rbac::Error::Denied))
    ));
    f.preview(other, "staff.warning", &warning).await?;
    f.db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_staff_revisions_advance_only_on_confirmation() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let requester = f.staff(66).await?;
    let warning = StaffInput::default();
    assert_eq!(f.revision().await?, 0);
    f.preview(requester, "staff.warning", &warning).await?;
    let older = f.preview(requester, "staff.warning", &warning).await?;
    let newer = f.preview(requester, "staff.warning", &warning).await?;
    assert_eq!(f.revision().await?, 0, "a preview takes no revision");
    let intent = f.service.intent(older).await?;
    assert_eq!(intent.params.get("sanction_revision"), None);

    // The reviewed page binds the confirmation, and its replay stays idempotent.
    let review = || -> Result<Review, Error> {
        Ok(Review {
            binding: Some(intent.decision_token("confirm", None)?),
            ..Review::default()
        })
    };
    for _ in 0..2 {
        f.service
            .advance(requester, older, staff_reason(), review()?)
            .await?;
    }
    advance_test(&f.service, requester, newer, staff_reason()).await?;
    assert_eq!(f.revision().await?, 2);
    for (id, revision) in [(older, 1), (newer, 2)] {
        let request = f.store.get(id).await?.ok_or(Error::NotFound)?;
        assert_eq!(request.params["sanction_revision"], revision);
        let stored = f.service.intent(id).await?;
        assert_eq!(stored.params, request.params);
    }

    // Before confirmation the reviewers' tokens cannot equal those of the final intent.
    let second = f
        .preview(requester, "staff.ban", &ban(Expiry::Permanent))
        .await?;
    let before = f
        .service
        .intent(second)
        .await?
        .decision_token("approve", None)?;
    advance_test(&f.service, requester, second, staff_reason()).await?;
    let confirmed = f.service.intent(second).await?;
    assert_eq!(confirmed.params["sanction_revision"], 3);
    assert_ne!(before, confirmed.decision_token("approve", None)?);
    f.db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_staff_commands_refuse_the_character_owner() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let (requester, owner) = (f.staff(67).await?, f.staff(68).await?);
    f.give_character(owner.account).await?;
    for (operation, input) in [
        ("staff.warning", StaffInput::default()),
        ("staff.ban", ban(Expiry::Permanent)),
    ] {
        assert!(matches!(
            f.preview(owner, operation, &input).await,
            Err(CommandError::Denied)
        ));
    }
    let id = f
        .preview(requester, "staff.ban", &ban(Expiry::Permanent))
        .await?;
    f.refresh().await?;
    advance_test(&f.service, requester, id, staff_reason()).await?;
    let dry_run = f
        .service
        .initial_preview_id(id, None)
        .await?
        .ok_or(Error::NotFound)?;
    f.claim(dry_run).await?;
    let digest = json!({"digest": "preview-digest", "effects": []});
    assert_eq!(f.post(dry_run, Value::Null, digest).await?, 200);
    f.refresh().await?;
    let op = f.service.operation("staff.ban")?;
    let intent = f.service.intent(id).await?;
    assert!(!f.service.reviewable(&intent, op, owner.account).await?);
    for action in [Action::Approve, Action::Reject] {
        assert!(matches!(
            advance_test(&f.service, owner, id, action).await,
            Err(CommandError::Denied)
        ));
    }
    assert!(f.store.get(id).await?.is_none());
    let refused = f.audits("console.command.staff_refused", None).await?;
    assert_eq!(refused.len(), 4);
    assert!(refused.iter().all(|(_, after)| after["reason"] == "denied"));

    // Another reviewer still can decide.
    let approver = f.staff(69).await?;
    assert!(f.service.reviewable(&intent, op, approver.account).await?);
    advance_test(&f.service, approver, id, Action::Approve).await?;
    assert!(f.store.get(id).await?.is_some());
    f.db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_staff_commands_reach_suspended_owners() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let requester = f.staff(70).await?;
    let warning = StaffInput::default();
    f.owner_status("suspended").await?;
    let id = f.preview(requester, "staff.warning", &warning).await?;
    advance_test(&f.service, requester, id, staff_reason()).await?;
    f.answer(id).await?;
    assert_eq!(f.status(id).await?, Status::Succeeded);
    f.owner_status("closed").await?;
    assert!(matches!(
        f.preview(requester, "staff.warning", &warning).await,
        Err(CommandError::Store(Error::NotFound))
    ));
    f.db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_unban_offers_only_bans_that_can_still_hold() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let (requester, approver) = (f.staff(71).await?, f.staff(72).await?);
    let id = f
        .preview(requester, "staff.ban", &ban(Expiry::Minutes(60)))
        .await?;
    f.approve(requester, approver, id).await?;
    for (status, offered) in [
        ("queued", 1),
        ("delivered", 1),
        ("in_progress", 1),
        ("expired", 1),
        ("failed", 0),
        ("rejected", 0),
        ("cancelled", 0),
        ("succeeded", 1),
    ] {
        sqlx::query("UPDATE admin_control_requests SET status=$2 WHERE request_id=$1")
            .bind(id)
            .bind(status)
            .execute(&f.db.pool)
            .await?;
        let bans = f.bans().await?;
        assert_eq!(bans.len(), offered, "{status}");
    }
    sqlx::query(
        "UPDATE admin_control_command_intents
         SET params=jsonb_set(params,'{expires_at}','\"2026-01-01T00:00:00Z\"') WHERE id=$1",
    )
    .bind(id)
    .execute(&f.db.pool)
    .await?;
    assert!(f.bans().await?.is_empty());
    f.db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_staff_limit_reads_only_recent_audit_rows() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    sqlx::query(
        "INSERT INTO audit_log(action,target,before,after,request_id,created_at)
         SELECT $1,'x','null','null',uuidv7(),clock_timestamp()-n*interval '1 hour'
         FROM generate_series(1,2000) n",
    )
    .bind(staff::ADMITTED)
    .execute(&f.db.pool)
    .await?;
    sqlx::query("ANALYZE audit_log").execute(&f.db.pool).await?;
    let explain = format!("EXPLAIN {}", staff::RECENT);
    let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(explain))
        .bind([staff::ADMITTED])
        .bind(Uuid::now_v7())
        .fetch_all(&f.db.pool)
        .await?;
    let plan = plan.join("\n");
    assert!(plan.contains("audit_log_created_id_idx"), "{plan}");
    assert!(plan.contains("Index Cond: (created_at >"), "{plan}");
    f.db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_temporary_sanctions_start_on_confirmation() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let requester = f.staff(73).await?;
    for (operation, minutes) in [("staff.ban", 30), ("staff.namelock", 1)] {
        let id = f
            .preview(requester, operation, &ban(Expiry::Minutes(minutes)))
            .await?;
        // The requester takes ten minutes to confirm.
        sqlx::query(
            "UPDATE admin_control_command_intents SET created_at=created_at-interval '10 minutes'
             WHERE id=$1",
        )
        .bind(id)
        .execute(&f.db.pool)
        .await?;
        let waiting = f.service.intent(id).await?;
        assert_eq!(waiting.params["expires_in_minutes"], minutes);
        assert_eq!(waiting.params.get("expires_at"), None);
        let review = || -> Result<Review, Error> {
            Ok(Review {
                binding: Some(waiting.decision_token("confirm", None)?),
                digest: Some(waiting.confirmation_digest()?),
                target: Some(waiting.confirmation_target()),
            })
        };
        let before = OffsetDateTime::now_utc().replace_nanosecond(0)?;
        // A repeated confirmation is the same decision and keeps the first end.
        let mut ends = Vec::new();
        for _ in 0..2 {
            f.service
                .advance(requester, id, staff_reason(), review()?)
                .await?;
            let params = f.service.intent(id).await?.params;
            assert_eq!(params.get("expires_in_minutes"), None);
            ends.push(params["expires_at"].as_str().ok_or("no end")?.to_owned());
        }
        assert_eq!(ends[0], ends[1]);
        let end = OffsetDateTime::parse(&ends[0], &Rfc3339)?;
        let full = Duration::minutes(minutes.into());
        assert!(
            end >= before + full,
            "{operation} lost part of its duration"
        );
        assert!(end <= OffsetDateTime::now_utc() + full);
        let sent = f.service.initial_preview_id(id, None).await?.unwrap_or(id);
        let request = f.store.get(sent).await?.ok_or(Error::NotFound)?;
        assert_eq!(request.params["expires_at"], ends[0].as_str());
        assert_eq!(request.params.get("expires_in_minutes"), None);
        let admitted = f.audits("console.command.staff_admitted", Some(id)).await?;
        assert_eq!(admitted[0].1["expires_in_minutes"], minutes);
        let numbered = f.audits("console.command.staff_numbered", Some(id)).await?;
        assert_eq!(numbered[0].1["expires_at"], ends[0].as_str());
    }
    f.db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_unban_reaches_a_ban_behind_many_newer_ones() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let (requester, approver) = (f.staff(74).await?, f.staff(75).await?);
    let id = f
        .preview(requester, "staff.ban", &ban(Expiry::Permanent))
        .await?;
    f.approve(requester, approver, id).await?;
    let sanction: Uuid = f.bans().await?[0].sanction_id.parse()?;
    // Fifty newer bans of the same character.
    for _ in 0..50 {
        let copy = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO admin_control_requests
             SELECT (jsonb_populate_record(r,jsonb_build_object('request_id',$2::uuid,
                 'admin_operation_id',$2::uuid,'nonce','\\x'||replace($2::text,'-','')))).*
             FROM admin_control_requests r WHERE request_id=$1",
        )
        .bind(id)
        .bind(copy)
        .execute(&f.db.pool)
        .await?;
        sqlx::query(
            "INSERT INTO admin_control_command_intents
             SELECT (jsonb_populate_record(i,jsonb_build_object('id',$2::uuid,'dispatched',$2::uuid,
                 'created_at',clock_timestamp(),
                 'params',jsonb_set(i.params,'{sanction_id}',to_jsonb($2::text))))).*
             FROM admin_control_command_intents i WHERE id=$1",
        )
        .bind(id)
        .bind(copy)
        .execute(&f.db.pool)
        .await?;
    }
    let newest = f.service.liftable_bans(f.world, f.character, None).await?;
    assert_eq!(newest.shown.len(), 50);
    assert!(newest.shown.iter().all(|ban| ban.id != id));
    let older = f
        .service
        .liftable_bans(f.world, f.character, newest.older)
        .await?;
    assert_eq!(older.shown.len(), 1);
    assert_eq!(older.shown[0].id, id);
    assert_eq!(older.older, None);

    let lift = |sanction| StaffInput {
        sanction: Some(sanction),
        ..StaffInput::default()
    };
    f.preview(requester, "staff.unban", &lift(sanction)).await?;
    assert!(matches!(
        f.preview(requester, "staff.unban", &lift(Uuid::now_v7()))
            .await,
        Err(CommandError::Store(Error::InvalidInput))
    ));
    // Lifting names an existing sanction, so it needs the right to read them.
    sqlx::query(
        "DELETE FROM role_permissions WHERE permission='game.sanction.read'
         AND role_id=(SELECT id FROM roles WHERE key='game_operator')",
    )
    .execute(&f.db.pool)
    .await?;
    assert!(matches!(
        f.preview(requester, "staff.unban", &lift(sanction)).await,
        Err(CommandError::Authorization(rbac::Error::Denied))
    ));
    f.preview(requester, "staff.warning", &StaffInput::default())
        .await?;
    f.db.close().await;
    Ok(())
}

/// "Termination unconfirmed" says that the effect is unknown. It settles
/// nothing: the kick ages into an unknown outcome and a later success counts.
#[tokio::test]
async fn postgres_unconfirmed_termination_never_settles_a_kick() -> TestResult {
    const UNCONFIRMED: &str = "SESSION_TERMINATION_UNCONFIRMED";
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open_with(vec!["player.kick".into()]).await?;
    sqlx::query(
        "INSERT INTO role_permissions(role_id,permission)
         SELECT id,p FROM roles, unnest(ARRAY['game.player.read','game.player.moderate']) p
         WHERE key='game_operator' ON CONFLICT DO NOTHING",
    )
    .execute(&f.db.pool)
    .await?;
    let requester = f.staff(94).await?;
    let target = Target {
        world_id: Some(f.world.to_string()),
        character_id: Some(f.character.to_string()),
        ..Target::default()
    };
    let params = json!({"expected_session_generation": "7"}).to_string();
    let id = f
        .service
        .preview(requester, "player.kick", target, &params)
        .await?;
    advance_test(&f.service, requester, id, staff_reason()).await?;
    f.claim(id).await?;
    assert_eq!(f.refuse(id, UNCONFIRMED).await?, 400);
    assert_eq!(f.status(id).await?, Status::Delivered);

    sqlx::query(
        "UPDATE admin_control_requests SET issued_at=clock_timestamp()-interval '61 seconds',
         expires_at=clock_timestamp()-interval '1 second' WHERE request_id=$1",
    )
    .bind(id)
    .execute(&f.db.pool)
    .await?;
    assert_eq!(f.store.expire_due().await?, 1);
    assert_eq!(f.refuse(id, UNCONFIRMED).await?, 400);
    assert_eq!(f.status(id).await?, Status::Expired);
    assert!(f.store.results(id, 1).await?.is_empty());
    // The page reports a broken result only from this audit entry.
    assert!(
        f.audits("console.command.result_refused", Some(id))
            .await?
            .is_empty()
    );

    let done = json!({"fenced_session_generation": "7"});
    assert_eq!(f.post(id, done, Value::Null).await?, 200);
    assert_eq!(f.status(id).await?, Status::Succeeded);
    f.db.close().await;
    Ok(())
}

#[tokio::test]
async fn staff_commands_stay_disabled_and_unlisted_by_default() -> TestResult {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let store = Store::new(pool.clone(), Config { enabled: true });
    let commands = Commands::new(pool, store, None, true);
    for op in catalog::STAFF_OPERATIONS {
        assert!(matches!(commands.operation(op.name), Err(Error::Disabled)));
        assert!(definitions().all(|listed| listed.name != op.name));
        assert!(all_definitions().any(|listed| listed.name == op.name));
    }
    Ok(())
}

#[test]
fn namelock_result_requires_applied_bound_success() {
    let params = json!({"sanction_id":Uuid::now_v7(),"sanction_revision":2});
    let mut result = params.clone();
    result["enforcement"] = json!("applied");
    let valid =
        |value: &Value| result_schema::valid_operation_result("staff.namelock", 1, &params, value);
    assert!(valid(&result));
    result["enforcement"] = json!("pending");
    assert!(!valid(&result));
    result["enforcement"] = json!("applied");
    result["sanction_revision"] = json!(1);
    assert!(!valid(&result));
}

#[tokio::test]
async fn postgres_namelock_live_and_replayed_results_converge() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let mut f = Fixture::open().await?;
    f.namelock_ledger = true;
    let requester = f.staff(61).await?;
    let id = f
        .preview(requester, "staff.namelock", &ban(Expiry::Permanent))
        .await?;
    advance_test(&f.service, requester, id, staff_reason()).await?;
    f.claim(id).await?;
    assert_ne!(f.receipt(id, "pending").await?, 200);
    let count = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM character_namelocks WHERE character_id=$1",
        )
        .bind(f.character)
    };
    assert_eq!(count().fetch_one(&f.db.pool).await?, 0);
    assert_eq!(f.receipt(id, "applied").await?, 200);
    let request = f.store.get(id).await?.ok_or(Error::NotFound)?;
    let result = f.store.results(id, 1).await?.pop().ok_or(Error::NotFound)?;
    let mut tx = f.db.pool.begin().await?;
    crate::control::store::project_namelock(
        &mut tx,
        &request,
        Status::Succeeded,
        &result.payload["result"],
        result.game_ledger_id.as_deref(),
    )
    .await?;
    tx.commit().await?;
    assert_eq!(count().fetch_one(&f.db.pool).await?, 1);

    // A success recorded before the projection existed reaches it on replay.
    sqlx::query("DELETE FROM character_namelocks WHERE character_id=$1")
        .bind(f.character)
        .execute(&f.db.pool)
        .await?;
    for _ in 0..2 {
        let mut tx = f.db.pool.begin().await?;
        crate::control::store::project_retained_namelock(&mut tx, &request).await?;
        tx.commit().await?;
        assert_eq!(count().fetch_one(&f.db.pool).await?, 1);
    }
    f.db.close().await;
    Ok(())
}
