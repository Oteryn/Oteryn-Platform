use super::*;
use crate::control::commands::correction::{NamelockRef, RenameInput};
use oteryn_characters::services::{Services, Settings};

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
struct Renames {
    f: Fixture,
    published: std::sync::atomic::AtomicU64,
}

impl Renames {
    async fn open() -> Result<Self, Box<dyn std::error::Error>> {
        let mut f = Fixture::open_with(vec![catalog::RENAME.into()]).await?;
        f.service = f.service.with_character_services(settings());
        sqlx::query(
            "INSERT INTO role_permissions(role_id,permission)
             SELECT id,'game.player.rename.staff' FROM roles
             WHERE key='game_operator' ON CONFLICT DO NOTHING",
        )
        .execute(&f.db.pool)
        .await?;
        Ok(Self {
            f,
            published: 0.into(),
        })
    }

    /// Game publishes the character and a complete watermark, live for 30 seconds.
    async fn publish(&self, name: &str, character_revision: u64) -> TestResult {
        self.publish_for(self.f.owner, name, character_revision)
            .await
    }

    async fn publish_for(&self, owner: Uuid, name: &str, character_revision: u64) -> TestResult {
        self.f.refresh().await?;
        let revision = 1 + self
            .published
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let at = OffsetDateTime::now_utc().unix_timestamp().to_string();
        let services = Services::new(self.f.db.pool.clone(), settings());
        // The wire is strict about member order.
        let snapshot = format!(
            "{{\"contract_version\":2,\"operation\":\"PublishCharacterServiceStateV2\",\"source_authority\":\"{AUTHORITY}\",\"account_id\":\"{}\",\"character_id\":\"{}\",\"projection_epoch\":\"1\",\"projection_revision\":\"{revision}\",\"source_observed_at\":\"{at}\",\"character_revision\":\"{character_revision}\",\"world_id\":\"{}\",\"name\":\"{name}\",\"sex\":null,\"lifecycle\":\"ACTIVE\",\"deletion_operation_id\":null,\"deletion_scheduled_at\":null,\"deletion_effective_at\":null}}",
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

    /// Everything after the confirmation, up to the approver's turn.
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
    let r = Renames::open().await?;
    let f = &r.f;
    let (requester, approver) = (f.staff(71).await?, f.staff(72).await?);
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
    assert!(f.store.get(id).await?.is_none(), "waits for approval");
    assert!(matches!(
        advance_test(&f.service, requester, id, Action::Approve).await,
        Err(CommandError::Store(Error::SelfApproval))
    ));
    r.game_preview(id).await?;
    r.publish("Test Character", 8).await?;
    advance_test(&f.service, approver, id, Action::Approve).await?;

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
    assert_eq!(dispatched[0].1["approver"], json!(approver.account));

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
    let r = Renames::open().await?;
    let f = &r.f;
    let (requester, approver) = (f.staff(73).await?, f.staff(74).await?);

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
    assert_eq!(reasons.len(), 11);
    assert_eq!(
        reasons.iter().filter(|r| **r == "invalid_input").count(),
        9,
        "{reasons:?}"
    );

    // The generic path never admits it.
    assert!(matches!(
        f.service
            .preview(
                requester,
                catalog::RENAME,
                Target {
                    world_id: Some(f.world.to_string()),
                    character_id: Some(f.character.to_string()),
                    account_ref: Some(f.owner.to_string()),
                    node_id: None,
                },
                r#"{"expected_character_revision":"8","requested_name":"Aldric","evidence_ref":"case:42"}"#,
            )
            .await,
        Err(CommandError::Store(Error::Disabled))
    ));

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
    // approval may use what the operator saw.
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
        advance_test(&f.service, approver, late, Action::Approve).await,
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
    let r = Renames::open().await?;
    let f = &r.f;
    let (requester, owner, approver) = (f.staff(78).await?, f.staff(79).await?, f.staff(80).await?);
    f.give_character(owner.account).await?;
    r.publish_for(owner.account, "Test Character", 8).await?;
    assert!(matches!(
        r.preview(owner, &rename("Aldric", 8)).await,
        Err(CommandError::Denied)
    ));
    let id = r.preview(requester, &rename("Aldric", 8)).await?;
    advance_test(&f.service, requester, id, staff_reason()).await?;
    r.game_preview(id).await?;
    r.publish_for(owner.account, "Test Character", 8).await?;
    let op = f.service.command(catalog::RENAME)?;
    let intent = f.service.intent(id).await?;
    assert!(!f.service.reviewable(&intent, op, owner.account).await?);
    for action in [Action::Approve, Action::Reject] {
        assert!(matches!(
            advance_test(&f.service, owner, id, action).await,
            Err(CommandError::Denied)
        ));
    }
    assert!(f.store.get(id).await?.is_none());
    assert_eq!(r.reasons().await?, ["denied", "denied", "denied"]);
    advance_test(&f.service, approver, id, Action::Approve).await?;
    assert!(f.store.get(id).await?.is_some());
    r.f.db.close().await;
    Ok(())
}

#[tokio::test]
async fn staff_rename_is_disabled_and_listed_only_as_a_filter_by_default() -> TestResult {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let store = Store::new(pool.clone(), Config { enabled: true });
    let commands = Commands::new(pool, store, None, true);
    assert!(matches!(
        commands.command(catalog::RENAME),
        Err(Error::Disabled)
    ));
    assert!(definitions().all(|op| op.name != catalog::RENAME));
    assert!(all_definitions().any(|op| op.name == catalog::RENAME));
    Ok(())
}
