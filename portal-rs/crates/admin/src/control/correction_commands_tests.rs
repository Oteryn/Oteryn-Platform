use super::*;
use crate::control::commands::correction::{NamelockRef, RenameInput};
use oteryn_characters::services::{Services, Settings};

#[path = "placement_commands_tests.rs"]
mod placement;

const AUTHORITY: &str = "oteryn:character-services:primary";
const REFUSED: &str = "console.command.correction_refused";

fn settings() -> Settings {
    Settings {
        projection_enabled: true,
        projection_authority: AUTHORITY.into(),
        clock_uncertainty_seconds: Some(0),
        freshness_seconds: Some(30),
        ..Settings::default()
    }
}

fn rename(name: &str, revision: u64) -> RenameInput {
    RenameInput {
        requested_name: name.into(),
        expected_revision: revision,
        evidence_ref: "case:42".into(),
        namelock: None,
    }
}

/// The character and the Game projection revision published for it.
struct Published {
    f: Fixture,
    owner: Uuid,
    published: std::sync::atomic::AtomicU64,
}

impl Published {
    async fn open() -> Result<Self, Box<dyn std::error::Error>> {
        let operations = catalog::CORRECTIONS.iter().chain(&["staff.warning"]);
        let mut f = Fixture::open_with(operations.map(|name| (*name).to_owned()).collect()).await?;
        f.service = f.service.with_character_services(settings());
        sqlx::query(
            "INSERT INTO role_permissions(role_id,permission)
             SELECT id,p FROM roles, unnest(ARRAY['game.player.rename.staff',
                'game.player.outfit.correct','game.player.item.compensate',
                'game.player.item.confiscate','game.player.transfer.placement']) p
             WHERE key='game_operator' ON CONFLICT DO NOTHING",
        )
        .execute(&f.db.pool)
        .await?;
        Ok(Self {
            owner: f.owner,
            f,
            published: 0.into(),
        })
    }

    /// Game publishes the character and a complete watermark, live for 30 seconds.
    async fn publish(&self, name: &str, character_revision: u64) -> TestResult {
        self.publish_state(name, character_revision, "ACTIVE").await
    }

    async fn publish_state(&self, name: &str, character_revision: u64, state: &str) -> TestResult {
        let owner = self.owner;
        self.f.refresh().await?;
        let revision = 1 + self
            .published
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let at = OffsetDateTime::now_utc().unix_timestamp().to_string();
        let services = Services::new(self.f.db.pool.clone(), settings());
        let deletion = if state == "ACTIVE" {
            "\"deletion_operation_id\":null,\"deletion_scheduled_at\":null,\"deletion_effective_at\":null".into()
        } else {
            format!(
                "\"deletion_operation_id\":\"{}\",\"deletion_scheduled_at\":\"{at}\",\"deletion_effective_at\":\"{at}0\"",
                Uuid::now_v7(),
            )
        };
        // The wire is strict about member order.
        let snapshot = format!(
            "{{\"contract_version\":2,\"operation\":\"PublishCharacterServiceStateV2\",\"source_authority\":\"{AUTHORITY}\",\"account_id\":\"{}\",\"character_id\":\"{}\",\"projection_epoch\":\"1\",\"projection_revision\":\"{revision}\",\"source_observed_at\":\"{at}\",\"character_revision\":\"{character_revision}\",\"world_id\":\"{}\",\"name\":\"{name}\",\"sex\":null,\"lifecycle\":\"{state}\",{deletion}}}",
            owner, self.f.character, self.f.world,
        );
        services.ingest(snapshot.as_bytes(), false).await?;
        let watermark = format!(
            "{{\"contract_version\":2,\"operation\":\"PublishCharacterServiceWatermarkV2\",\"source_authority\":\"{AUTHORITY}\",\"projection_epoch\":\"1\",\"complete_through\":\"{at}\",\"observed_at\":\"{at}\"}}"
        );
        services.ingest(watermark.as_bytes(), true).await?;
        Ok(())
    }

    async fn preview(
        &self,
        actor: CheckContext,
        input: &RenameInput,
    ) -> Result<Uuid, CommandError> {
        self.f
            .service
            .preview_rename(
                actor,
                &self.f.world.to_string(),
                &self.f.character.to_string(),
                input,
            )
            .await
    }

    async fn reasons(&self) -> Result<Vec<Value>, sqlx::Error> {
        Ok(self
            .f
            .audits(REFUSED, None)
            .await?
            .into_iter()
            .map(|(_, after)| after["reason"].clone())
            .collect())
    }

    /// Everything after the confirmation, up to the decision on the Game preview.
    async fn game_preview(&self, id: Uuid) -> TestResult {
        let preview = self
            .f
            .service
            .initial_preview_id(id, None)
            .await?
            .ok_or(Error::NotFound)?;
        self.f.claim(preview).await?;
        let digest = json!({"digest": "preview-digest", "effects": []});
        assert_eq!(self.f.post(preview, Value::Null, digest).await?, 200);
        Ok(())
    }
}

#[tokio::test]
async fn postgres_staff_rename_reaches_a_signed_game_receipt() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let (requester, other) = (f.staff(71).await?, f.staff(72).await?);
    r.publish("Test Character", 8).await?;
    let subject = f.service.correction_subject(f.world, f.character).await?;
    assert_eq!(
        (subject.name.as_str(), subject.character_revision),
        ("Test Character", 8)
    );

    let lock = NamelockRef {
        stream: Uuid::now_v7(),
        revision: 3,
    };
    let input = RenameInput {
        namelock: Some(lock),
        ..rename("Aldric Vale", 8)
    };
    let id = r.preview(requester, &input).await?;
    assert!(f.store.get(id).await?.is_none(), "preview only");
    let admitted = f
        .audits("console.command.correction_admitted", Some(id))
        .await?;
    assert_eq!(admitted.len(), 1);
    assert_eq!(
        admitted[0].0,
        json!({"name": "Test Character", "character_revision": "8"})
    );
    assert_eq!(admitted[0].1["risk"], "R3");
    assert_eq!(admitted[0].1["params"]["requested_name"], "Aldric Vale");

    r.publish("Test Character", 8).await?;
    advance_test(&f.service, requester, id, staff_reason()).await?;
    assert!(
        f.store.get(id).await?.is_none(),
        "waits for the Game preview"
    );
    assert!(matches!(
        advance_test(&f.service, requester, id, Action::Execute).await,
        Err(CommandError::Store(Error::Unavailable))
    ));
    r.game_preview(id).await?;
    r.publish("Test Character", 8).await?;
    assert!(
        f.store.get(id).await?.is_none(),
        "waits for the requester to carry it out"
    );
    // Nobody else decides on it, and nobody approves it.
    let intent = f.service.intent(id).await?;
    let op = f.service.command(catalog::RENAME)?;
    assert!(!f.service.reviewable(&intent, op, other.account).await?);
    assert!(
        f.service
            .pending(other.account, &[catalog::RENAME])
            .await?
            .is_empty()
    );
    for (actor, action) in [
        (other, Action::Execute),
        (other, Action::Approve),
        (other, Action::Reject),
        (other, Action::Cancel),
        (requester, Action::Approve),
        (requester, Action::Reject),
    ] {
        assert!(matches!(
            advance_test(&f.service, actor, id, action).await,
            Err(CommandError::Store(Error::NotFound))
        ));
    }
    let (_, reviewed) = f
        .service
        .approval_preview(&intent, None)
        .await?
        .ok_or(Error::NotFound)?;
    for review in [
        Review::default(),
        Review {
            digest: Some("0".repeat(64)),
            ..Review::default()
        },
        Review {
            digest: Some(reviewed),
            binding: Some(intent.decision_token("confirm", None)?),
            ..Review::default()
        },
    ] {
        assert!(matches!(
            f.service
                .advance(requester, id, Action::Execute, review)
                .await,
            Err(CommandError::Store(Error::Conflict))
        ));
    }
    assert!(f.store.get(id).await?.is_none(), "refusals send nothing");
    // A second click sends nothing again.
    let (first, second) = tokio::join!(
        advance_test(&f.service, requester, id, Action::Execute),
        advance_test(&f.service, requester, id, Action::Execute),
    );
    assert_eq!((first?, second?), (id, id));
    assert_eq!(
        advance_test(&f.service, requester, id, Action::Execute).await?,
        id
    );
    assert!(matches!(
        advance_test(&f.service, requester, id, Action::Cancel).await,
        Err(CommandError::Store(Error::Conflict))
    ));

    let request = f.store.get(id).await?.ok_or(Error::NotFound)?;
    assert_eq!(request.operation, "character.rename.staff");
    assert_eq!(request.target.account_ref, Some(f.owner.to_string()));
    assert_eq!(request.target.character_id, Some(f.character.to_string()));
    assert_eq!(request.params["expected_character_revision"], "8");
    assert_eq!(
        request.params["namelock_ref"],
        json!({"sanction_stream_id": lock.stream, "decision_revision": "3"})
    );
    let dispatched = f
        .audits("console.command.correction_dispatched", Some(id))
        .await?;
    assert_eq!(dispatched.len(), 1);
    assert_eq!(dispatched[0].1["executed_by"], json!(requester.account));
    assert!(dispatched[0].1.get("approver").is_none());

    // One requester, no approver anywhere, and the Game preview it is bound to.
    assert_eq!(request.params["preview_digest"], "preview-digest");
    assert_eq!(request.approvals, json!([]));
    let wire: Value = serde_json::from_slice(&request.canonical_envelope)?;
    assert_eq!(wire["approvals"], json!([]));
    assert_eq!(wire["risk_class"], "R3");
    assert_eq!(wire["dry_run"], false);
    assert_eq!(wire["actor"]["admin_id"], json!(requester.account));
    assert_eq!(request.actor, requester.account);
    let preview_id = f
        .service
        .initial_preview_id(id, None)
        .await?
        .ok_or(Error::NotFound)?;
    let dry_run = f.store.get(preview_id).await?.ok_or(Error::NotFound)?;
    assert!(dry_run.dry_run);
    assert_ne!(dry_run.request_id, request.request_id);
    assert_ne!(dry_run.admin_operation_id, request.admin_operation_id);
    assert_eq!(f.service.intent(id).await?.approved_by, None);
    let executed = f.audits("console.command.executed", Some(id)).await?;
    assert_eq!(executed.len(), 1);
    assert_eq!(executed[0].1["preview_id"], json!(preview_id));
    assert!(
        executed[0].1["preview_digest"]
            .as_str()
            .is_some_and(|d| d.len() == 64)
    );
    assert_eq!(executed[0].1["reason"]["ticket_ref"], "CASE-42");
    let actors: Vec<(String, Uuid)> = sqlx::query_as(
        "SELECT action,actor FROM audit_log WHERE request_id=$1 AND action=ANY($2) ORDER BY action",
    )
    .bind(id)
    .bind(
        [
            "approved",
            "confirmed",
            "executed",
            "preview_bound",
            "previewed",
        ]
        .map(|name| format!("console.command.{name}")),
    )
    .fetch_all(&f.db.pool)
    .await?;
    assert_eq!(
        actors,
        ["confirmed", "executed", "preview_bound", "previewed"]
            .map(|name| (format!("console.command.{name}"), requester.account))
    );

    // Only a result that carries out this rename settles it.
    f.claim(id).await?;
    let result = |name: &str, revision: &str| {
        json!({
            "previous_name": "Test Character", "name": name,
            "character_revision": revision, "projection_epoch": "1",
            "projection_revision": "9",
        })
    };
    for wrong in [result("Someone Else", "9"), result("Aldric Vale", "8")] {
        assert_ne!(f.post(id, wrong, Value::Null).await?, 200);
        assert_ne!(f.status(id).await?, Status::Succeeded);
    }
    assert_eq!(
        f.post(id, result("Aldric Vale", "9"), Value::Null).await?,
        200
    );
    assert_eq!(f.status(id).await?, Status::Succeeded);
    r.f.db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_staff_rename_refuses_and_audits() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let requester = f.staff(73).await?;

    // No published character state: nothing to bind the rename to.
    f.refresh().await?;
    assert!(matches!(
        r.preview(requester, &rename("Aldric", 8)).await,
        Err(CommandError::Unavailable(
            "commands-character-state-unavailable"
        ))
    ));
    r.publish("Test Character", 8).await?;
    for input in [
        RenameInput::default(),
        rename("A", 8),
        rename("Aldric  Vale", 8),
        rename("Aldric1", 8),
        rename(&"a".repeat(30), 8),
        rename("Test Character", 8),
        rename("Aldric", 0),
        rename("Stara Kurwa", 8),
        rename("Game Master", 8),
        RenameInput {
            evidence_ref: String::new(),
            ..rename("Aldric", 8)
        },
        RenameInput {
            namelock: Some(NamelockRef {
                stream: Uuid::now_v7(),
                revision: 0,
            }),
            ..rename("Aldric", 8)
        },
    ] {
        assert!(
            matches!(
                r.preview(requester, &input).await,
                Err(CommandError::Store(Error::InvalidInput))
            ),
            "{input:?}"
        );
    }
    assert!(matches!(
        r.preview(requester, &rename("Aldric", 7)).await,
        Err(CommandError::Store(Error::Conflict))
    ));
    let reasons = r.reasons().await?;
    assert_eq!(reasons.len(), 13);
    assert_eq!(
        reasons.iter().filter(|r| **r == "invalid_input").count(),
        11,
        "{reasons:?}"
    );

    // The generic path never admits it, so a rename cannot be scheduled either.
    for due_at in [None, Some(OffsetDateTime::now_utc() + Duration::hours(1))] {
        assert!(matches!(
        f.service
            .preview_with_schedule(
                requester,
                catalog::RENAME,
                Target {
                    world_id: Some(f.world.to_string()),
                    character_id: Some(f.character.to_string()),
                    account_ref: Some(f.owner.to_string()),
                    node_id: None,
                },
                r#"{"expected_character_revision":"8","requested_name":"Aldric","evidence_ref":"case:42"}"#,
                due_at,
            )
            .await,
        Err(CommandError::Store(Error::Disabled))
    ));
    }
    let schedules: i64 =
        sqlx::query_scalar("SELECT count(*) FROM admin_control_scheduled_commands")
            .fetch_one(&f.db.pool)
            .await?;
    assert_eq!(schedules, 0);

    // Wrong world.
    r.publish("Test Character", 8).await?;
    assert!(
        f.service
            .preview_rename(
                requester,
                &Uuid::now_v7().to_string(),
                &f.character.to_string(),
                &rename("Aldric", 8),
            )
            .await
            .is_err()
    );

    // The character changed after the preview: neither confirmation nor
    // execution may use what the operator saw.
    let early = r.preview(requester, &rename("Aldric", 8)).await?;
    let late = r.preview(requester, &rename("Aldric", 8)).await?;
    advance_test(&f.service, requester, late, staff_reason()).await?;
    r.game_preview(late).await?;
    r.publish("Other Name", 9).await?;
    assert!(matches!(
        advance_test(&f.service, requester, early, staff_reason()).await,
        Err(CommandError::Store(Error::Conflict))
    ));
    assert!(matches!(
        advance_test(&f.service, requester, late, Action::Execute).await,
        Err(CommandError::Store(Error::Conflict))
    ));
    for id in [early, late] {
        assert!(f.store.get(id).await?.is_none());
        assert_eq!(f.audits(REFUSED, Some(id)).await?.len(), 1);
    }

    // The permission is its own.
    sqlx::query(
        "DELETE FROM role_permissions WHERE permission='game.player.rename.staff'
         AND role_id=(SELECT id FROM roles WHERE key='game_operator')",
    )
    .execute(&f.db.pool)
    .await?;
    assert!(matches!(
        r.preview(requester, &rename("Aldric", 9)).await,
        Err(CommandError::Authorization(rbac::Error::Denied))
    ));
    r.f.db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_staff_rename_refuses_the_character_owner() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let mut r = Published::open().await?;
    let (requester, owner) = (r.f.staff(78).await?, r.f.staff(79).await?);
    r.f.give_character(owner.account).await?;
    r.owner = owner.account;
    let f = &r.f;
    r.publish("Test Character", 8).await?;
    assert!(matches!(
        r.preview(owner, &rename("Aldric", 8)).await,
        Err(CommandError::Denied)
    ));
    let id = r.preview(requester, &rename("Aldric", 8)).await?;
    advance_test(&f.service, requester, id, staff_reason()).await?;
    r.game_preview(id).await?;
    r.publish("Test Character", 8).await?;
    let op = f.service.command(catalog::RENAME)?;
    let intent = f.service.intent(id).await?;
    assert!(!f.service.reviewable(&intent, op, owner.account).await?);
    for action in [Action::Approve, Action::Execute, Action::Reject] {
        assert!(matches!(
            advance_test(&f.service, owner, id, action).await,
            Err(CommandError::Denied)
        ));
    }
    assert!(f.store.get(id).await?.is_none());
    assert_eq!(r.reasons().await?, ["denied"; 4]);
    // The character reached the requester after the preview.
    let mine = r.preview(requester, &rename("Aldric", 8)).await?;
    advance_test(&f.service, requester, mine, staff_reason()).await?;
    r.game_preview(mine).await?;
    sqlx::query("UPDATE pd_ownership_baselines SET account_id=$2 WHERE account_id=$1")
        .bind(owner.account)
        .bind(requester.account)
        .execute(&f.db.pool)
        .await?;
    f.refresh().await?;
    assert!(matches!(
        advance_test(&f.service, requester, mine, Action::Execute).await,
        Err(CommandError::Unavailable(
            "commands-staff-owner-unavailable"
        ))
    ));
    assert!(f.store.get(mine).await?.is_none());
    sqlx::query("UPDATE pd_ownership_baselines SET account_id=$2 WHERE account_id=$1")
        .bind(requester.account)
        .bind(owner.account)
        .execute(&f.db.pool)
        .await?;
    r.publish("Test Character", 8).await?;
    advance_test(&f.service, requester, id, Action::Execute).await?;
    assert!(f.store.get(id).await?.is_some());
    r.f.db.close().await;
    Ok(())
}

/// Confirmed, answered by Game and not yet carried out.
async fn previewed_rename(
    r: &Published,
    actor: CheckContext,
) -> Result<Uuid, Box<dyn std::error::Error>> {
    r.publish("Test Character", 8).await?;
    let id = r.preview(actor, &rename("Aldric", 8)).await?;
    advance_test(&r.f.service, actor, id, staff_reason()).await?;
    r.game_preview(id).await?;
    r.publish("Test Character", 8).await?;
    Ok(id)
}

#[tokio::test]
async fn postgres_staff_rename_execution_needs_a_current_step_up_and_preview() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let requester = f.staff(90).await?;
    let execute = |id| advance_test(&f.service, requester, id, Action::Execute);
    let id = previewed_rename(&r, requester).await?;

    // The password proof, then the authenticator proof, is older than five minutes.
    let sudo = |minutes: i32| {
        sqlx::query("UPDATE web_sessions SET sudo_until=clock_timestamp()+make_interval(mins => $2) WHERE account_id=$1")
            .bind(requester.account)
            .bind(minutes)
            .execute(&f.db.pool)
    };
    sudo(9).await?;
    assert!(matches!(execute(id).await, Err(CommandError::Sudo)));
    sudo(14).await?;
    sqlx::raw_sql("ALTER TABLE audit_log DISABLE TRIGGER USER")
        .execute(&f.db.pool)
        .await?;
    sqlx::query(
        "UPDATE audit_log SET created_at=created_at-interval '6 minutes'
         WHERE actor=$1 AND action='console.command.totp_verified'",
    )
    .bind(requester.account)
    .execute(&f.db.pool)
    .await?;
    assert!(matches!(execute(id).await, Err(CommandError::Sudo)));
    assert!(f.store.get(id).await?.is_none());
    record_test_totp(&f.db.pool, requester).await?;

    // The dry run is no longer current.
    let preview = f
        .service
        .initial_preview_id(id, None)
        .await?
        .ok_or(Error::NotFound)?;
    let expire = |seconds: i32| {
        sqlx::query("UPDATE admin_control_requests SET expires_at=clock_timestamp()+make_interval(secs => $2) WHERE request_id=$1")
            .bind(preview)
            .bind(seconds)
            .execute(&f.db.pool)
    };
    expire(0).await?;
    assert!(matches!(
        execute(id).await,
        Err(CommandError::Store(Error::Unavailable))
    ));
    expire(60).await?;

    // Permission withdrawn, then the operation switched off, after the preview.
    let removed = sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(requester.account)
        .execute(&f.db.pool)
        .await?;
    assert_eq!(removed.rows_affected(), 1);
    assert!(matches!(
        execute(id).await,
        Err(CommandError::Authorization(rbac::Error::Denied))
    ));
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_operator'")
        .bind(requester.account)
        .execute(&f.db.pool)
        .await?;
    sqlx::query("UPDATE admin_control_agents SET advertised_operations='[]'")
        .execute(&f.db.pool)
        .await?;
    assert!(matches!(
        execute(id).await,
        Err(CommandError::Unavailable("commands-agent-unavailable"))
    ));
    // The rename taken off the allowlist, then the whole command surface switched off.
    let pool = f.db.pool.clone();
    for (operation, enabled) in [(catalog::COMPENSATE, true), (catalog::RENAME, false)] {
        let store = Store::new(pool.clone(), Config { enabled: true })
            .with_phase2_allowlist(Phase2Allowlist::new(vec![operation.into()])?);
        let off = Commands::new(pool.clone(), store, None, enabled);
        assert!(matches!(
            off.advance(requester, id, Action::Execute, Review::default())
                .await,
            Err(CommandError::Store(Error::Disabled))
        ));
    }
    assert!(f.store.get(id).await?.is_none());
    sqlx::query("UPDATE admin_control_agents SET advertised_operations=$1")
        .bind(json!([{"operation":catalog::RENAME,"operation_version":1,"kind":"command"}]))
        .execute(&f.db.pool)
        .await?;

    // An intent lives for 15 minutes.
    let age = |minutes: i32| {
        sqlx::query("UPDATE admin_control_command_intents SET created_at=clock_timestamp()-make_interval(mins => $2) WHERE id=$1")
            .bind(id)
            .bind(minutes)
            .execute(&f.db.pool)
    };
    age(16).await?;
    assert!(matches!(execute(id).await, Err(CommandError::Expired)));
    age(1).await?;

    r.publish("Test Character", 8).await?;
    execute(id).await?;
    let request = f.store.get(id).await?.ok_or(Error::NotFound)?;
    let wire: Value = serde_json::from_slice(&request.canonical_envelope)?;
    let step = OffsetDateTime::parse(
        wire["actor"]["step_up_at"]
            .as_str()
            .ok_or(Error::NotFound)?,
        &Rfc3339,
    )?;
    let age = request.issued_at - step;
    assert!(
        (Duration::ZERO..Duration::minutes(5)).contains(&age),
        "{age}"
    );
    r.f.db.close().await;
    Ok(())
}

/// The state that the command history shows its requester.
async fn history_state(f: &Fixture, viewer: CheckContext, id: Uuid) -> Result<String, Error> {
    let rows: Vec<(Uuid, Uuid, String, Value, String)> =
        sqlx::query_as(include_str!("../console/command_history.sql"))
            .bind(viewer.account)
            .bind(vec![catalog::RENAME])
            .bind(catalog::RENAME)
            .bind(None::<Uuid>)
            .bind("")
            .bind("")
            .bind(None::<Uuid>)
            .bind(catalog::RENAME)
            .fetch_all(&f.db.pool)
            .await?;
    rows.into_iter()
        .find(|row| row.0 == id)
        .map(|row| row.4)
        .ok_or(Error::NotFound)
}

#[tokio::test]
async fn postgres_staff_rename_can_be_cancelled_by_its_requester() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let (requester, other) = (f.staff(91).await?, f.staff(92).await?);
    r.publish("Test Character", 8).await?;
    let early = r.preview(requester, &rename("Aldric", 8)).await?;
    let late = previewed_rename(&r, requester).await?;
    assert_eq!(
        history_state(f, requester, late).await?,
        "pending-execution"
    );
    // The receipt asks for a confirmation only until the rename is cancelled.
    let confirmable = async |id| -> Result<bool, Error> {
        let intent = f.service.intent(id).await?;
        assert!(!intent.confirmable(other.account, OffsetDateTime::now_utc()));
        Ok(intent.confirmable(requester.account, OffsetDateTime::now_utc()))
    };
    assert!(confirmable(early).await? && !confirmable(late).await?);
    for id in [early, late] {
        assert!(matches!(
            advance_test(&f.service, other, id, Action::Cancel).await,
            Err(CommandError::Store(Error::NotFound))
        ));
        assert!(!f.service.intent(id).await?.cancelled);
        for _ in 0..2 {
            assert_eq!(
                advance_test(&f.service, requester, id, Action::Cancel).await?,
                id
            );
        }
        assert!(f.service.intent(id).await?.cancelled);
        assert!(!confirmable(id).await?);
        assert_eq!(
            f.audits("console.command.cancelled", Some(id)).await?.len(),
            1
        );
        for action in [staff_reason(), Action::Execute] {
            assert!(matches!(
                advance_test(&f.service, requester, id, action).await,
                Err(CommandError::Store(Error::Conflict))
            ));
        }
        assert!(f.store.get(id).await?.is_none());
    }
    assert_eq!(history_state(f, requester, late).await?, "cancelled");
    // Cancelling and carrying out at the same time never does both.
    let raced = previewed_rename(&r, requester).await?;
    let (cancelled, executed) = tokio::join!(
        advance_test(&f.service, requester, raced, Action::Cancel),
        advance_test(&f.service, requester, raced, Action::Execute),
    );
    assert_ne!(cancelled.is_ok(), executed.is_ok());
    assert_eq!(f.store.get(raced).await?.is_some(), executed.is_ok());
    assert_eq!(f.service.intent(raced).await?.cancelled, cancelled.is_ok());
    r.f.db.close().await;
    Ok(())
}

/// A rejection from the earlier two-person flow survives the change of rules.
#[tokio::test]
async fn postgres_rejected_staff_rename_stays_rejected() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let (requester, reviewer) = (f.staff(95).await?, f.staff(96).await?);
    let id = previewed_rename(&r, requester).await?;
    let now = OffsetDateTime::now_utc();
    let intent = f.service.intent(id).await?;
    assert!(intent.ready_to_execute(requester.account, now));
    assert!(intent.withdrawable(requester.account, now));
    let mut tx = f.db.pool.begin().await?;
    command_audit(
        &mut tx,
        id,
        reviewer.account,
        "console.command.rejected",
        json!({}),
    )
    .await?;
    tx.commit().await?;
    let intent = f.service.intent(id).await?;
    assert_eq!(intent.rejected_by, Some(reviewer.account));
    assert!(!intent.ready_to_execute(requester.account, now));
    assert!(!intent.withdrawable(requester.account, now));
    for action in [Action::Execute, Action::Cancel] {
        assert!(matches!(
            advance_test(&f.service, requester, id, action).await,
            Err(CommandError::Store(Error::Conflict))
        ));
    }
    assert!(f.store.get(id).await?.is_none());
    let intent = f.service.intent(id).await?;
    assert!(intent.dispatched.is_none() && !intent.cancelled);
    assert_eq!(history_state(f, requester, id).await?, "refused");
    r.f.db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_item_corrections_keep_two_people() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let (requester, approver) = (f.staff(93).await?, f.staff(94).await?);
    for (operation, params) in [
        (catalog::COMPENSATE, compensation()),
        (catalog::CONFISCATE, confiscation()),
    ] {
        let id = correct(&r, requester, operation, Some(params)).await?;
        advance_test(&f.service, requester, id, staff_reason()).await?;
        r.game_preview(id).await?;
        r.publish("Test Character", 8).await?;
        for (actor, action) in [
            (requester, Action::Execute),
            (approver, Action::Execute),
            (requester, Action::Cancel),
        ] {
            assert!(matches!(
                advance_test(&f.service, actor, id, action).await,
                Err(CommandError::Store(Error::NotFound))
            ));
        }
        assert!(matches!(
            advance_test(&f.service, requester, id, Action::Approve).await,
            Err(CommandError::Store(Error::SelfApproval))
        ));
        assert!(f.store.get(id).await?.is_none(), "{operation}");
        // Even past the decision checks, nothing goes out without a second person.
        let op = f.service.command(operation)?;
        let intent = f.service.intent(id).await?;
        let mut tx = f.db.pool.begin().await?;
        assert!(matches!(
            f.service.dispatch(&mut tx, &intent, op, None, id).await,
            Err(CommandError::Store(Error::SelfApproval))
        ));
        tx.rollback().await?;
        let pending = f.service.pending(approver.account, &[operation]).await?;
        assert_eq!(pending.iter().map(|i| i.id).collect::<Vec<_>>(), [id]);
        assert!(f.service.reviewable(&intent, op, approver.account).await?);
        advance_test(&f.service, approver, id, Action::Approve).await?;
        let request = f.store.get(id).await?.ok_or(Error::NotFound)?;
        assert_eq!(
            request.approvals[0]["approver"],
            json!(approver.account),
            "{operation}"
        );
        assert_eq!(
            f.service.intent(id).await?.approved_by,
            Some(approver.account)
        );
    }
    r.f.db.close().await;
    Ok(())
}

/// Every operation a browser can store: only the rename runs with one person,
/// and it keeps the dry run and the step-up.
#[test]
fn only_the_rename_drops_the_second_person() {
    let mut single = Vec::new();
    for op in all_definitions() {
        if op.minimum >= signer::RiskClass::R3 || op.name == "node.drain" {
            assert!(requires_preview(op), "{}", op.name);
            if !requires_second_person(op) {
                single.push(op.name);
            }
        } else {
            assert!(!requires_second_person(op), "{}", op.name);
        }
    }
    assert_eq!(single, [catalog::RENAME]);
}

#[tokio::test]
async fn corrections_are_disabled_and_listed_only_as_a_filter_by_default() -> TestResult {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let store = Store::new(pool.clone(), Config { enabled: true });
    let commands = Commands::new(pool, store, None, true);
    for name in catalog::CORRECTIONS {
        assert!(matches!(commands.command(name), Err(Error::Disabled)));
        assert!(definitions().all(|op| op.name != name));
        assert!(all_definitions().any(|op| op.name == name));
    }
    Ok(())
}

fn outfit() -> Value {
    json!({
        "outfit_key": "outfit.citizen", "colours": [1, 2, 3, 4], "addons": 3,
        "content_revision": "content-8", "expected_appearance_revision": "5",
        "expected_entitlement_revision": "6", "evidence_ref": "case:42",
    })
}

fn compensation() -> Value {
    json!({
        "expected_inventory_revision": "11", "item_definition_key": "item:sword",
        "definition_revision": "r1", "quantity": 2, "provenance_ref": "loss-log:9",
        "line_id": "line-1", "loss_id": "loss-1", "expected_loss_revision": "3",
    })
}

fn confiscation() -> Value {
    json!({
        "expected_inventory_revision": "11", "item_definition_key": "item:sword",
        "definition_revision": "r1", "quantity": 1, "provenance_ref": "trade-log:9",
        "line_id": "line-1", "item_instance_id": "item-1",
        "custody_location": "character_backpack", "expected_custody_revision": "4",
    })
}

async fn correct(
    r: &Published,
    actor: CheckContext,
    operation: &str,
    params: Option<Value>,
) -> Result<Uuid, CommandError> {
    r.publish("Test Character", 8)
        .await
        .map_err(|_| Error::Unavailable)?;
    prepare(r, actor, operation, params).await
}

/// The operator submits the form against whatever is published now.
async fn prepare(
    r: &Published,
    actor: CheckContext,
    operation: &str,
    params: Option<Value>,
) -> Result<Uuid, CommandError> {
    let f = &r.f;
    f.service
        .preview_correction(
            actor,
            operation,
            (&f.world.to_string(), &f.character.to_string()),
            params,
        )
        .await
}

/// A posted result that does not carry out the correction never settles it.
async fn settles_only_with(f: &Fixture, id: Uuid, wrong: &[Value], right: Value) -> TestResult {
    f.claim(id).await?;
    for result in wrong {
        assert_ne!(f.post(id, result.clone(), Value::Null).await?, 200);
        assert_ne!(f.status(id).await?, Status::Succeeded, "{result}");
    }
    assert_eq!(f.post(id, right, Value::Null).await?, 200);
    assert_eq!(f.status(id).await?, Status::Succeeded);
    Ok(())
}

fn with(value: &Value, key: &str, change: Value) -> Value {
    let mut value = value.clone();
    value[key] = change;
    value
}

#[tokio::test]
async fn postgres_outfit_and_item_corrections_reach_a_signed_game_receipt() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let (requester, approver) = (f.staff(75).await?, f.staff(76).await?);

    // R2: the requester's confirmation is enough.
    let id = correct(&r, requester, catalog::OUTFIT, Some(outfit())).await?;
    assert!(f.store.get(id).await?.is_none(), "preview only");
    advance_test(&f.service, requester, id, staff_reason()).await?;
    let request = f.store.get(id).await?.ok_or(Error::NotFound)?;
    assert_eq!(request.params, outfit());
    assert_eq!(request.target.account_ref, Some(f.owner.to_string()));
    let look = json!({"outfit_key": "outfit.citizen", "colours": [1, 2, 3, 4], "addons": 3});
    let result = json!({
        "display_look": look, "appearance_revision": "6", "character_revision": "9",
        "projection_revision": "10",
    });
    let other = with(&result, "display_look", with(&look, "addons", json!(0)));
    settles_only_with(f, id, &[other], result).await?;
    let audits = f
        .audits("console.command.correction_dispatched", Some(id))
        .await?;
    assert_eq!(audits.len(), 1);
    assert_eq!(
        audits[0].0,
        json!({"expected_appearance_revision": "5", "expected_entitlement_revision": "6"})
    );
    assert_eq!(audits[0].1["risk"], "R2");

    // R3: a second person and the Game preview.
    let id = correct(&r, requester, catalog::COMPENSATE, Some(compensation())).await?;
    f.approve(requester, approver, id).await?;
    let request = f.store.get(id).await?.ok_or(Error::NotFound)?;
    assert_eq!(
        request.params,
        with(&compensation(), "preview_digest", json!("preview-digest"))
    );
    let result = json!({
        "item_instance_id": "item-7", "quantity": 2, "inventory_revision": "12",
        "custody_revision": "1", "loss_revision": "4", "remaining_quantity": 0,
    });
    let preview_body = json!({
        "loss_id": "loss-1", "provenance_ref": "loss-log:9", "definition_key": "item:sword",
        "definition_revision": "r1", "quantity": 2, "remaining_quantity": 2,
        "inventory_revision": "11", "loss_revision": "3",
        "preview": {"digest": "preview-digest", "effects": []},
    });
    settles_only_with(
        f,
        id,
        &[with(&result, "quantity", json!(1)), preview_body],
        result,
    )
    .await?;

    // R4: the same path, executed only with the approved preview.
    let id = correct(&r, requester, catalog::CONFISCATE, Some(confiscation())).await?;
    f.approve(requester, approver, id).await?;
    let request = f.store.get(id).await?.ok_or(Error::NotFound)?;
    assert_eq!(request.params["preview_digest"], "preview-digest");
    let audits = f
        .audits("console.command.correction_dispatched", Some(id))
        .await?;
    assert_eq!(audits[0].1["risk"], "R4");
    assert_eq!(audits[0].1["approver"], json!(approver.account));
    let result = json!({
        "item_instance_id": "item-1", "quantity": 1, "inventory_revision": "12",
        "custody_revision": "5",
    });
    settles_only_with(
        f,
        id,
        &[with(&result, "item_instance_id", json!("item-2"))],
        result,
    )
    .await?;
    r.f.db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_outfit_and_item_corrections_refuse_and_audit() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let requester = f.staff(77).await?;
    let bad = [
        (catalog::OUTFIT, None),
        (
            catalog::OUTFIT,
            Some(with(&outfit(), "colours", json!([1, 2, 3]))),
        ),
        (
            catalog::OUTFIT,
            Some(with(&outfit(), "colours", json!([1, 2, 3, 65_536]))),
        ),
        (
            catalog::OUTFIT,
            Some(with(&outfit(), "evidence_ref", json!("a b"))),
        ),
        (
            catalog::OUTFIT,
            Some(with(&outfit(), "mount_key", json!(""))),
        ),
        (
            catalog::COMPENSATE,
            Some(with(&compensation(), "quantity", json!(101))),
        ),
        (
            catalog::COMPENSATE,
            Some(with(&compensation(), "preview_digest", json!("forged"))),
        ),
        (
            catalog::COMPENSATE,
            Some(with(&compensation(), "loss_id", json!("a".repeat(129)))),
        ),
        (
            catalog::CONFISCATE,
            Some(with(&confiscation(), "custody_location", json!("depot"))),
        ),
        (
            catalog::CONFISCATE,
            Some(with(&confiscation(), "quantity", json!(0))),
        ),
    ];
    for (operation, params) in &bad {
        assert!(
            matches!(
                correct(&r, requester, operation, params.clone()).await,
                Err(CommandError::Store(Error::InvalidInput))
            ),
            "{operation} {params:?}"
        );
    }
    let refused = f.audits(REFUSED, None).await?;
    assert_eq!(refused.len(), bad.len());
    assert!(
        refused
            .iter()
            .all(|(_, after)| after["reason"] == "invalid_input")
    );

    // Lapsed ownership evidence stops a prepared correction.
    let id = correct(&r, requester, catalog::OUTFIT, Some(outfit())).await?;
    sqlx::query(
        "UPDATE account_character_feed SET complete_through=complete_through-120 WHERE id=1",
    )
    .execute(&f.db.pool)
    .await?;
    assert!(matches!(
        advance_test(&f.service, requester, id, staff_reason()).await,
        Err(CommandError::Unavailable(
            "commands-staff-owner-unavailable"
        ))
    ));
    assert!(f.store.get(id).await?.is_none());

    // Each correction has its own permission.
    for (operation, permission, params) in [
        (catalog::OUTFIT, "game.player.outfit.correct", outfit()),
        (
            catalog::COMPENSATE,
            "game.player.item.compensate",
            compensation(),
        ),
        (
            catalog::CONFISCATE,
            "game.player.item.confiscate",
            confiscation(),
        ),
    ] {
        correct(&r, requester, operation, Some(params.clone())).await?;
        sqlx::query(
            "DELETE FROM role_permissions WHERE permission=$1
             AND role_id=(SELECT id FROM roles WHERE key='game_operator')",
        )
        .bind(permission)
        .execute(&f.db.pool)
        .await?;
        assert!(
            matches!(
                correct(&r, requester, operation, Some(params)).await,
                Err(CommandError::Authorization(rbac::Error::Denied))
            ),
            "{operation}"
        );
    }
    r.f.db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_outfit_and_item_corrections_refuse_the_character_owner() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let mut r = Published::open().await?;
    let (requester, owner, approver) = (
        r.f.staff(81).await?,
        r.f.staff(82).await?,
        r.f.staff(83).await?,
    );
    r.f.give_character(owner.account).await?;
    r.owner = owner.account;
    let f = &r.f;
    for (operation, params) in [
        (catalog::OUTFIT, outfit()),
        (catalog::COMPENSATE, compensation()),
        (catalog::CONFISCATE, confiscation()),
    ] {
        assert!(
            matches!(
                correct(&r, owner, operation, Some(params)).await,
                Err(CommandError::Denied)
            ),
            "{operation}"
        );
    }
    for (operation, params) in [
        (catalog::COMPENSATE, compensation()),
        (catalog::CONFISCATE, confiscation()),
    ] {
        let id = correct(&r, requester, operation, Some(params)).await?;
        advance_test(&f.service, requester, id, staff_reason()).await?;
        let preview = f
            .service
            .initial_preview_id(id, None)
            .await?
            .ok_or(Error::NotFound)?;
        f.claim(preview).await?;
        let digest = json!({"digest": "preview-digest", "effects": []});
        assert_eq!(f.post(preview, Value::Null, digest).await?, 200);
        f.refresh().await?;
        let op = f.service.command(operation)?;
        let intent = f.service.intent(id).await?;
        assert!(!f.service.reviewable(&intent, op, owner.account).await?);
        for action in [Action::Approve, Action::Reject] {
            assert!(matches!(
                advance_test(&f.service, owner, id, action).await,
                Err(CommandError::Denied)
            ));
        }
        assert!(f.store.get(id).await?.is_none());
        assert!(f.service.reviewable(&intent, op, approver.account).await?);
    }
    r.f.db.close().await;
    Ok(())
}

/// A character under deletion, in an unfinished owner service or without a
/// current published state is corrected no sooner than it is renamed.
#[tokio::test]
async fn postgres_every_correction_waits_for_a_free_character() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let (requester, approver) = (f.staff(84).await?, f.staff(85).await?);
    let corrections = [
        (catalog::RENAME, rename("Aldric", 8).params()),
        (catalog::OUTFIT, outfit()),
        (catalog::COMPENSATE, compensation()),
        (catalog::CONFISCATE, confiscation()),
    ];
    let refused = async |key: &str, state: &str| -> TestResult {
        for (operation, params) in &corrections {
            let refused = prepare(&r, requester, operation, Some(params.clone())).await;
            assert!(
                matches!(refused, Err(CommandError::Unavailable(found)) if found == key),
                "{operation} {state}: {refused:?}"
            );
        }
        Ok(())
    };
    f.refresh().await?;
    refused("commands-character-state-unavailable", "unpublished").await?;

    r.publish("Test Character", 8).await?;
    let mut prepared = Vec::new();
    for (operation, params) in &corrections {
        prepared.push(prepare(&r, requester, operation, Some(params.clone())).await?);
    }
    let waiting = prepared[2];
    advance_test(&f.service, requester, waiting, staff_reason()).await?;
    r.game_preview(waiting).await?;

    let service = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,
             binding_json,intent_json)
         VALUES($1,uuidv7(),'fixture:'||$1,'RenameCharacter',$2,$3,'{}')",
    )
    .bind(service)
    .bind(f.owner)
    .bind(json!({"character_id": f.character}).to_string())
    .execute(&f.db.pool)
    .await?;
    refused("commands-character-busy", "owner service").await?;
    // What was prepared before the service began stops as well.
    for id in [prepared[0], prepared[1], prepared[3]] {
        assert!(matches!(
            advance_test(&f.service, requester, id, staff_reason()).await,
            Err(CommandError::Unavailable("commands-character-busy"))
        ));
    }
    assert!(matches!(
        advance_test(&f.service, approver, waiting, Action::Approve).await,
        Err(CommandError::Unavailable("commands-character-busy"))
    ));
    for id in prepared {
        assert!(f.store.get(id).await?.is_none());
    }
    sqlx::query("DELETE FROM character_commands WHERE id=$1")
        .bind(service)
        .execute(&f.db.pool)
        .await?;

    r.publish_state("Test Character", 9, "DELETION_PENDING")
        .await?;
    refused("commands-character-state-unavailable", "deletion").await?;
    r.f.db.close().await;
    Ok(())
}

/// One operator has ten staff actions a minute, whichever kind they are.
#[tokio::test]
async fn postgres_sanctions_and_corrections_share_one_limit() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let (requester, other) = (f.staff(86).await?, f.staff(87).await?);
    let warning = StaffInput::default();
    for _ in 0..5 {
        f.preview(requester, "staff.warning", &warning).await?;
        correct(&r, requester, catalog::OUTFIT, Some(outfit())).await?;
    }
    assert!(matches!(
        f.preview(requester, "staff.warning", &warning).await,
        Err(CommandError::RateLimited)
    ));
    assert!(matches!(
        correct(&r, requester, catalog::OUTFIT, Some(outfit())).await,
        Err(CommandError::RateLimited)
    ));
    let warned = f.preview(other, "staff.warning", &warning).await?;
    let corrected = correct(&r, other, catalog::OUTFIT, Some(outfit())).await?;

    // Dispatches are counted the same way.
    for action in ["staff_dispatched", "correction_dispatched"] {
        sqlx::query(
            "INSERT INTO audit_log(actor,action,target,before,after,request_id)
             SELECT $1,'console.command.'||$2,'x','null','null',uuidv7()
             FROM generate_series(1,5)",
        )
        .bind(other.account)
        .bind(action)
        .execute(&f.db.pool)
        .await?;
    }
    for id in [warned, corrected] {
        assert!(matches!(
            advance_test(&f.service, other, id, staff_reason()).await,
            Err(CommandError::RateLimited)
        ));
        assert!(f.store.get(id).await?.is_none());
    }
    r.f.db.close().await;
    Ok(())
}

/// Game may answer an item dry run with the pinned preview body. It is taken
/// only when it previews this request under the digest that gets approved.
#[tokio::test]
async fn postgres_item_previews_must_match_the_request() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let (requester, approver) = (f.staff(88).await?, f.staff(89).await?);
    let digest = json!({"digest": "preview-digest", "effects": []});
    let compensated = json!({
        "loss_id": "loss-1", "provenance_ref": "loss-log:9", "definition_key": "item:sword",
        "definition_revision": "r1", "quantity": 2, "remaining_quantity": 0,
        "inventory_revision": "11", "loss_revision": "3", "preview": digest,
    });
    let confiscated = json!({
        "item_instance_id": "item-1", "item_definition_key": "item:sword",
        "definition_revision": "r1", "quantity": 1, "provenance_ref": "trade-log:9",
        "line_id": "line-1", "custody_location": "character_backpack",
        "parent_item_instance_id": "backpack-1", "placement_ordinal": "0",
        "inventory_revision": "11", "custody_revision": "4", "preview": digest,
    });
    let effect = json!({
        "item_instance_id": "item-1", "quantity": 1, "inventory_revision": "12",
        "custody_revision": "5",
    });
    // Game chooses these; the request does not name them.
    let free = ["parent_item_instance_id", "placement_ordinal"];
    for (operation, params, body) in [
        (catalog::COMPENSATE, compensation(), compensated),
        (catalog::CONFISCATE, confiscation(), confiscated),
    ] {
        let id = correct(&r, requester, operation, Some(params)).await?;
        advance_test(&f.service, requester, id, staff_reason()).await?;
        let preview = f
            .service
            .initial_preview_id(id, None)
            .await?
            .ok_or(Error::NotFound)?;
        f.claim(preview).await?;
        let mut wrong = vec![effect.clone(), json!({}), with(&body, "extra", json!("x"))];
        for (key, value) in body.as_object().into_iter().flatten() {
            if free.contains(&key.as_str()) {
                continue;
            }
            wrong.push(with(
                &body,
                key,
                match value {
                    Value::Number(_) => json!(-1),
                    Value::Object(_) => json!({"digest": "other-digest", "effects": []}),
                    _ => json!("other"),
                },
            ));
        }
        wrong.push(with(&body, "quantity", json!(7)));
        wrong.push(with(
            &body,
            "preview",
            json!({"digest": "preview-digest", "effects": [{"aggregate": "inventory", "id": "x"}]}),
        ));
        for body in wrong {
            assert_ne!(
                f.post(preview, body.clone(), digest.clone()).await?,
                200,
                "{operation} {body}"
            );
        }
        assert_eq!(f.post(preview, body, digest.clone()).await?, 200);
        r.publish("Test Character", 8).await?;
        advance_test(&f.service, approver, id, Action::Approve).await?;
        let request = f.store.get(id).await?.ok_or(Error::NotFound)?;
        assert_eq!(request.params["preview_digest"], "preview-digest");
    }

    // Every other dry run still answers with the preview alone.
    let id = correct(
        &r,
        requester,
        catalog::RENAME,
        Some(rename("Aldric", 8).params()),
    )
    .await?;
    advance_test(&f.service, requester, id, staff_reason()).await?;
    let preview = f
        .service
        .initial_preview_id(id, None)
        .await?
        .ok_or(Error::NotFound)?;
    f.claim(preview).await?;
    let body = json!({"preview": digest});
    assert_ne!(f.post(preview, body, digest.clone()).await?, 200);
    assert_eq!(f.post(preview, Value::Null, digest).await?, 200);
    r.f.db.close().await;
    Ok(())
}

/// Game refuses in its own words. The signed refusal settles the request, and
/// a code outside the pinned contract does not.
#[tokio::test]
async fn postgres_staff_rename_settles_a_signed_domain_refusal() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let requester = f.staff(90).await?;
    r.publish("Test Character", 8).await?;
    let id = r.preview(requester, &rename("Aldric", 8)).await?;
    advance_test(&f.service, requester, id, staff_reason()).await?;
    r.game_preview(id).await?;
    r.publish("Test Character", 8).await?;
    advance_test(&f.service, requester, id, Action::Execute).await?;
    f.claim(id).await?;
    for unknown in ["CHAR_CMD_UNHEARD_OF", "ADM_UNHEARD_OF", "unrecognised"] {
        assert_eq!(f.refuse(id, unknown).await?, 400, "{unknown}");
    }
    assert_eq!(f.status(id).await?, Status::Delivered);
    assert_eq!(f.refuse(id, "CHAR_CMD_NAME_UNAVAILABLE").await?, 200);
    assert_eq!(f.status(id).await?, Status::Rejected);
    let code: Option<String> =
        sqlx::query_scalar("SELECT error_code FROM admin_control_results WHERE request_id=$1")
            .bind(id)
            .fetch_one(&f.db.pool)
            .await?;
    assert_eq!(code.as_deref(), Some("CHAR_CMD_NAME_UNAVAILABLE"));
    r.f.db.close().await;
    Ok(())
}
