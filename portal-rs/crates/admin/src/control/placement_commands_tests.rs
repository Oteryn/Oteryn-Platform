use super::*;
use crate::control::commands::placement::{Move, PlacementInput, moves_target, notice, unsent};

const QUEUED: Option<&str> = Some("character-placement-queued");
const HELD: Option<&str> = Some("character-placement-held");

macro_rules! pinned {
    ($name:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            "fixtures/admin-control-gpo-v1/fixtures/gpo-14-b/",
            $name,
            ".json"
        )))
    };
}

fn id(value: &Value) -> Result<Uuid, Box<dyn std::error::Error>> {
    Ok(value.as_str().ok_or("not an id")?.parse()?)
}

fn placement(movement: Move) -> PlacementInput {
    PlacementInput {
        transfer_operation: Uuid::now_v7(),
        expected_revision: 8,
        capacity_reservation: Uuid::now_v7(),
        policy_revision: 2,
        repair_decision: Uuid::now_v7(),
        movement,
    }
}

fn to_world() -> PlacementInput {
    placement(Move::World {
        target: Uuid::now_v7(),
    })
}

fn to_channel() -> PlacementInput {
    placement(Move::Channel {
        from: Uuid::now_v7(),
        target: Uuid::now_v7(),
    })
}

async fn submit(
    r: &Published,
    actor: CheckContext,
    input: Option<&PlacementInput>,
) -> Result<Uuid, CommandError> {
    submit_at(r, actor, input, 8).await
}

/// Submit while Game publishes this character revision.
async fn submit_at(
    r: &Published,
    actor: CheckContext,
    input: Option<&PlacementInput>,
    revision: u64,
) -> Result<Uuid, CommandError> {
    r.publish("Test Character", revision)
        .await
        .map_err(|_| Error::Unavailable)?;
    send_form(r, actor, input).await
}

/// Submit against whatever is published now.
async fn send_form(
    r: &Published,
    actor: CheckContext,
    input: Option<&PlacementInput>,
) -> Result<Uuid, CommandError> {
    r.f.service
        .preview_placement(
            actor,
            (&r.f.world.to_string(), &r.f.character.to_string()),
            input,
        )
        .await
}

fn dry_run(f: &Fixture, revision: u64) -> Value {
    json!({"digest": "preview-digest", "effects": [{
        "aggregate": "character_placement", "id": f.character,
        "before_revision": revision.to_string(), "after_revision": (revision + 1).to_string(),
    }]})
}

/// The requester confirms and Game answers the dry run.
async fn previewed(f: &Fixture, requester: CheckContext, id: Uuid) -> TestResult {
    advance_test(&f.service, requester, id, staff_reason()).await?;
    let preview = f
        .service
        .initial_preview_id(id, None)
        .await?
        .ok_or(Error::NotFound)?;
    f.claim(preview).await?;
    assert_eq!(f.post(preview, Value::Null, dry_run(f, 8)).await?, 200);
    Ok(())
}

fn moved(f: &Fixture, input: &PlacementInput) -> Value {
    json!({
        "account_id": f.owner, "character_id": f.character,
        "character_revision": (input.expected_revision + 1).to_string(),
        "projection_epoch": "1", "projection_revision": "9", "recovery_generation": "7",
        "placement": match input.movement {
            Move::World { target } => json!({
                "command": "TransferCharacterWorld", "from_world_id": f.world, "world_id": target,
            }),
            Move::Channel { from, target } => json!({
                "command": "TransferCharacterChannel", "world_id": f.world,
                "from_channel_id": from, "channel_id": target,
            }),
        },
    })
}

#[test]
fn placement_parameters_match_the_pinned_requests() -> TestResult {
    let op = catalog::correction_operation(catalog::PLACEMENT).ok_or("placement")?;
    let request = pinned!("placement-world-staff-preview-request")?;
    let expected = &request["params"];
    let input = PlacementInput {
        transfer_operation: id(&expected["transfer_operation_id"])?,
        expected_revision: 4,
        capacity_reservation: id(&expected["capacity_reservation_ref"])?,
        policy_revision: 2,
        repair_decision: id(&expected["authorization"]["repair_decision_ref"])?,
        movement: Move::World {
            target: id(&expected["placement"]["target_world_id"])?,
        },
    };
    let target: Target = serde_json::from_value(request["target"].clone())?;
    let world = id(&request["target"]["world_id"])?;
    let character = id(&request["target"]["character_id"])?;
    let mut params = input.params(world, character);
    params["account_id"] = request["target"]["account_ref"].clone();
    assert_eq!(&params, expected);
    assert!(parse_params(op, &params.to_string()).is_ok());
    assert!(moves_target(&target, &params));
    assert!(validate_target(op, &target, &params).is_ok());

    // The Channel fixture is an owner's; the move itself has the same shape.
    let channel = pinned!("placement-channel-owner-request")?;
    let move_to = &channel["params"]["placement"];
    let built = PlacementInput {
        movement: Move::Channel {
            from: id(&move_to["expected_from_channel_id"])?,
            target: id(&move_to["target_channel_id"])?,
        },
        ..input
    }
    .params(id(&channel["target"]["world_id"])?, character);
    assert_eq!(&built["placement"], move_to);
    // An owner's consent needs its own record, which Platform does not hold.
    assert!(!moves_target(
        &serde_json::from_value(channel["target"].clone())?,
        &channel["params"]
    ));

    for (key, wrong) in [
        ("account_id", json!(Uuid::now_v7())),
        ("character_id", json!(Uuid::now_v7())),
        ("expected_character_revision", json!("5")),
        ("expected_lifecycle_revision", json!("5")),
        ("transfer_policy_revision", json!("99999999999999999999")),
    ] {
        assert!(!moves_target(&target, &with(&params, key, wrong)), "{key}");
    }
    for (key, wrong) in [
        ("expected_from_world_id", json!(Uuid::now_v7())),
        ("target_world_id", json!(world)),
    ] {
        let placement = with(&params["placement"], key, wrong);
        assert!(
            !moves_target(&target, &with(&params, "placement", placement)),
            "{key}"
        );
    }
    Ok(())
}

#[test]
fn placement_results_match_the_pinned_receipts() -> TestResult {
    let valid = |params: &Value, result: &Value| {
        result_schema::valid_operation_result(catalog::PLACEMENT, 1, params, result)
    };
    for (request, receipt) in [
        (
            pinned!("placement-world-staff-request")?,
            pinned!("placement-world-staff-committed")?,
        ),
        (
            pinned!("placement-channel-owner-request")?,
            pinned!("placement-channel-owner-committed")?,
        ),
    ] {
        let (params, result) = (&request["params"], &receipt["result"]);
        assert!(valid(params, result));
        for (key, wrong) in [
            ("account_id", json!(Uuid::now_v7())),
            ("character_id", json!(Uuid::now_v7())),
            (
                "character_revision",
                params["expected_character_revision"].clone(),
            ),
            ("character_revision", json!("05")),
            ("projection_epoch", json!("0")),
            ("projection_revision", json!("x")),
            ("recovery_generation", json!("0")),
            ("recovery_generation", json!("18446744073709551616")),
        ] {
            assert!(!valid(params, &with(result, key, wrong)), "{key}");
        }
        for key in result["placement"].as_object().ok_or("placement")?.keys() {
            let placement = with(&result["placement"], key, json!(Uuid::now_v7()));
            assert!(
                !valid(params, &with(result, "placement", placement)),
                "{key}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn postgres_placement_reaches_a_signed_game_receipt() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let (requester, approver) = (f.staff(92).await?, f.staff(93).await?);
    let second = PlacementInput {
        expected_revision: 9,
        ..to_channel()
    };
    for (revision, input) in [(8, to_world()), (9, second)] {
        let id = submit_at(&r, requester, Some(&input), revision).await?;
        assert!(f.store.get(id).await?.is_none(), "preview only");
        advance_test(&f.service, requester, id, staff_reason()).await?;
        let preview = f
            .service
            .initial_preview_id(id, None)
            .await?
            .ok_or(Error::NotFound)?;
        let request = f.store.get(preview).await?.ok_or(Error::NotFound)?;
        // The dry run has identities of its own and settles nothing.
        assert!(request.dry_run);
        assert_eq!(request.admin_operation_id, preview);
        assert_eq!(request.risk_class, RiskClass::R4);
        f.claim(preview).await?;
        let body = dry_run(f, revision);
        for wrong in [
            json!({"digest": "preview-digest", "effects": []}),
            json!({"digest": "preview-digest",
                   "effects": [body["effects"][0], body["effects"][0]]}),
        ] {
            assert_ne!(f.post(preview, Value::Null, wrong).await?, 200);
        }
        for (key, wrong) in [
            ("aggregate", json!("inventory")),
            ("id", json!(Uuid::now_v7())),
            ("before_revision", json!("7")),
            ("after_revision", json!("8")),
        ] {
            let effects = json!([with(&body["effects"][0], key, wrong)]);
            let wrong = with(&body, "effects", effects);
            assert_ne!(f.post(preview, Value::Null, wrong).await?, 200, "{key}");
        }
        assert_ne!(f.post(preview, moved(f, &input), body.clone()).await?, 200);
        assert_eq!(f.post(preview, Value::Null, body).await?, 200);
        assert_eq!(f.service.placement_hold(f.character).await?, None);
        assert!(matches!(
            advance_test(&f.service, requester, id, Action::Approve).await,
            Err(CommandError::Store(Error::SelfApproval))
        ));
        // Only a rename may be sent by one person.
        for person in [requester, approver] {
            assert!(matches!(
                advance_test(&f.service, person, id, Action::Execute).await,
                Err(CommandError::Store(Error::NotFound))
            ));
        }
        assert!(f.store.get(id).await?.is_none(), "waits for approval");
        r.publish("Test Character", revision).await?;
        advance_test(&f.service, approver, id, Action::Approve).await?;

        // Executed under the operation id that the capacity permit names.
        let request = f.store.get(id).await?.ok_or(Error::NotFound)?;
        assert_eq!(request.admin_operation_id, input.transfer_operation);
        assert_eq!(request.risk_class, RiskClass::R4);
        assert_eq!(request.target.account_ref, Some(f.owner.to_string()));
        let mut params = input.params(f.world, f.character);
        params["account_id"] = json!(f.owner);
        params["preview_digest"] = json!("preview-digest");
        assert_eq!(request.params, params);
        let audits = f
            .audits("console.command.correction_dispatched", Some(id))
            .await?;
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].0["world_id"], json!(f.world));
        assert_eq!(audits[0].0["character_revision"], revision.to_string());
        assert_eq!(audits[0].1["approver"], json!(approver.account));
        assert_eq!(f.service.placement_hold(f.character).await?, QUEUED);
        assert_eq!(notice(&request), QUEUED);

        let result = moved(f, &input);
        f.claim(id).await?;
        assert_eq!(f.service.placement_hold(f.character).await?, HELD);
        f.ledger.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_ne!(f.post(id, result.clone(), Value::Null).await?, 200);
        f.ledger.store(true, std::sync::atomic::Ordering::SeqCst);
        let other = with(&result, "character_id", json!(Uuid::now_v7()));
        assert_ne!(f.post(id, other, Value::Null).await?, 200);
        assert_eq!(f.post(id, result, Value::Null).await?, 200);
        assert_eq!(f.status(id).await?, Status::Succeeded);
        assert_eq!(f.service.placement_hold(f.character).await?, None);

        // The settled operation id moves nothing again.
        let again = PlacementInput {
            expected_revision: revision + 1,
            ..input
        };
        assert!(matches!(
            submit_at(&r, requester, Some(&again), revision + 1).await,
            Err(CommandError::Store(Error::Conflict))
        ));
    }
    r.f.db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_placement_refuses_and_audits() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let requester = f.staff(94).await?;
    let channel = Uuid::now_v7();
    let bad = [
        None,
        Some(placement(Move::World { target: f.world })),
        Some(placement(Move::World {
            target: Uuid::nil(),
        })),
        Some(placement(Move::Channel {
            from: channel,
            target: channel,
        })),
        Some(PlacementInput {
            transfer_operation: Uuid::nil(),
            ..to_world()
        }),
        Some(PlacementInput {
            capacity_reservation: Uuid::nil(),
            ..to_world()
        }),
        Some(PlacementInput {
            repair_decision: Uuid::nil(),
            ..to_world()
        }),
        Some(PlacementInput {
            policy_revision: 0,
            ..to_world()
        }),
        Some(PlacementInput {
            expected_revision: 0,
            ..to_world()
        }),
    ];
    for input in &bad {
        assert!(
            matches!(
                submit(&r, requester, input.as_ref()).await,
                Err(CommandError::Store(Error::InvalidInput))
            ),
            "{input:?}"
        );
    }
    let stale = PlacementInput {
        expected_revision: 7,
        ..to_world()
    };
    assert!(matches!(
        submit(&r, requester, Some(&stale)).await,
        Err(CommandError::Store(Error::Conflict))
    ));
    let reasons = r.reasons().await?;
    assert_eq!(reasons.len(), bad.len() + 1);
    assert_eq!(
        reasons.iter().filter(|r| **r == "invalid_input").count(),
        bad.len()
    );
    // Its own permission decides.
    submit(&r, requester, Some(&to_world())).await?;
    sqlx::query(
        "DELETE FROM role_permissions WHERE permission='game.player.transfer.placement'
         AND role_id=(SELECT id FROM roles WHERE key='game_operator')",
    )
    .execute(&f.db.pool)
    .await?;
    assert!(matches!(
        submit(&r, requester, Some(&to_world())).await,
        Err(CommandError::Authorization(rbac::Error::Denied))
    ));
    r.f.db.close().await;
    Ok(())
}

/// A sent move is never sent again and blocks every other one until Game
/// proves its outcome. A refusal alone is no proof.
#[tokio::test]
async fn postgres_unproven_placement_holds_the_character() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let (requester, approver) = (f.staff(95).await?, f.staff(96).await?);
    let (first, second) = (to_world(), to_channel());
    let sent = submit(&r, requester, Some(&first)).await?;
    // Two people may prepare the same operation; one of them sends it.
    let same = submit(&r, requester, Some(&first)).await?;
    let other = submit(&r, requester, Some(&second)).await?;
    for id in [sent, same, other] {
        r.publish("Test Character", 8).await?;
        previewed(f, requester, id).await?;
    }
    r.publish("Test Character", 8).await?;
    let attempt = |id| advance_test(&f.service, approver, id, Action::Approve);
    let race = tokio::join!(attempt(sent), attempt(same), attempt(other));
    let won = (race.0.is_ok(), race.1.is_ok(), race.2.is_ok());
    assert_eq!(
        [won.0, won.1, won.2].iter().filter(|won| **won).count(),
        1,
        "{won:?}"
    );
    let executed: Vec<Uuid> = sqlx::query_scalar(
        "SELECT request_id FROM admin_control_requests
         WHERE operation='character.transfer.placement' AND NOT dry_run",
    )
    .fetch_all(&f.db.pool)
    .await?;
    let [winner] = executed[..] else {
        return Err("one placement".into());
    };
    for id in [sent, same, other].into_iter().filter(|id| *id != winner) {
        assert!(matches!(
            advance_test(&f.service, approver, id, Action::Approve).await,
            Err(CommandError::Unavailable("character-placement-queued"))
        ));
    }

    f.claim(winner).await?;
    assert_eq!(f.refuse(winner, "ADM_BUSY").await?, 200);
    assert_eq!(f.status(winner).await?, Status::Rejected);
    for input in [to_world(), to_channel()] {
        assert!(matches!(
            submit(&r, requester, Some(&input)).await,
            Err(CommandError::Unavailable("character-placement-held"))
        ));
    }
    assert_eq!(f.service.placement_hold(f.character).await?, HELD);
    // Approving again returns the same receipt and sends nothing.
    r.publish("Test Character", 8).await?;
    advance_test(&f.service, approver, winner, Action::Approve).await?;
    let requests: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM admin_control_requests
         WHERE operation='character.transfer.placement' AND NOT dry_run",
    )
    .fetch_one(&f.db.pool)
    .await?;
    assert_eq!(requests, 1);
    // Only an open placement stops other corrections. This one was refused.
    correct(&r, requester, catalog::OUTFIT, Some(outfit())).await?;
    r.f.db.close().await;
    Ok(())
}

#[tokio::test]
async fn postgres_placement_refuses_the_character_owner() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let mut r = Published::open().await?;
    let (requester, owner) = (r.f.staff(97).await?, r.f.staff(98).await?);
    r.f.give_character(owner.account).await?;
    r.owner = owner.account;
    assert!(matches!(
        submit(&r, owner, Some(&to_world())).await,
        Err(CommandError::Denied)
    ));
    let id = submit(&r, requester, Some(&to_world())).await?;
    previewed(&r.f, requester, id).await?;
    r.publish("Test Character", 8).await?;
    assert!(matches!(
        advance_test(&r.f.service, owner, id, Action::Approve).await,
        Err(CommandError::Denied)
    ));
    assert!(r.f.store.get(id).await?.is_none());
    r.f.db.close().await;
    Ok(())
}

/// The execution window of one request passes.
async fn run_out(f: &Fixture, id: Uuid) -> TestResult {
    sqlx::query(
        "UPDATE admin_control_requests SET issued_at=clock_timestamp()-interval '61 seconds',
         expires_at=clock_timestamp()-interval '1 second' WHERE request_id=$1",
    )
    .bind(id)
    .execute(&f.db.pool)
    .await?;
    assert_eq!(f.store.expire_due().await?, 1);
    assert_eq!(f.status(id).await?, Status::Expired);
    Ok(())
}

/// Everything the agent can claim under this epoch.
async fn claimable(f: &Fixture, epoch: i64) -> Result<Vec<Uuid>, Error> {
    f.store.heartbeat("agent-a", epoch).await?;
    let batch = f
        .store
        .claim_channel(
            "agent-a",
            epoch,
            32,
            ChannelDelivery {
                worlds: &[f.world.to_string()],
                nodes: &[],
                validity: validity(),
            },
        )
        .await?;
    Ok(batch.iter().map(|request| request.request_id).collect())
}

/// A request that expired before any agent claimed it moved nothing. Once it
/// was handed out, the same expiry proves nothing.
#[tokio::test]
async fn postgres_only_a_sent_placement_holds_after_expiry() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let (requester, approver) = (f.staff(99).await?, f.staff(100).await?);
    let unclaimed = submit(&r, requester, Some(&to_world())).await?;
    previewed(f, requester, unclaimed).await?;
    r.publish("Test Character", 8).await?;
    advance_test(&f.service, approver, unclaimed, Action::Approve).await?;
    assert!(matches!(
        submit(&r, requester, Some(&to_world())).await,
        Err(CommandError::Unavailable("character-placement-queued"))
    ));
    run_out(f, unclaimed).await?;
    let request = f.store.get(unclaimed).await?.ok_or(Error::NotFound)?;
    assert_eq!(request.delivered_at, None);
    assert!(unsent(&request));
    assert_eq!(history_state(f, requester, unclaimed).await?, "expired");
    assert!(claimable(f, 1).await?.is_empty(), "never sent later");
    assert_eq!(f.service.placement_hold(f.character).await?, None);

    let sent = submit(&r, requester, Some(&to_world())).await?;
    previewed(f, requester, sent).await?;
    r.publish("Test Character", 8).await?;
    advance_test(&f.service, approver, sent, Action::Approve).await?;
    f.claim(sent).await?;
    run_out(f, sent).await?;
    let request = f.store.get(sent).await?.ok_or(Error::NotFound)?;
    assert!(request.delivered_at.is_some());
    assert_eq!(notice(&request), HELD);
    assert_eq!(history_state(f, requester, sent).await?, "timed-out");
    assert_eq!(f.service.placement_hold(f.character).await?, HELD);
    assert!(matches!(
        submit(&r, requester, Some(&to_world())).await,
        Err(CommandError::Unavailable("character-placement-held"))
    ));
    r.f.db.close().await;
    Ok(())
}

/// An agent that comes back under a new epoch cannot claim what was approved
/// for the old one. The character is free again when that request expires.
#[tokio::test]
async fn postgres_placement_survives_a_new_agent_epoch() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let (requester, approver) = (f.staff(101).await?, f.staff(102).await?);
    let id = submit(&r, requester, Some(&to_channel())).await?;
    previewed(f, requester, id).await?;
    r.publish("Test Character", 8).await?;
    advance_test(&f.service, approver, id, Action::Approve).await?;
    f.store
        .register_agent(&AgentHello {
            agent_id: "agent-a".into(),
            build: "phase2".into(),
            catalog_digest: vec![1; 32],
            advertised_operations: catalog::CORRECTIONS
                .iter()
                .map(|operation| AdvertisedOperation {
                    operation: (*operation).to_owned(),
                    operation_version: 1,
                    kind: Kind::Command,
                })
                .collect(),
            served_worlds: vec![f.world.to_string()],
            served_nodes: vec![],
            owner_epoch: 2,
        })
        .await?;
    assert!(claimable(f, 2).await?.is_empty());
    assert_eq!(f.service.placement_hold(f.character).await?, QUEUED);
    run_out(f, id).await?;
    assert_eq!(f.service.placement_hold(f.character).await?, None);
    submit(&r, requester, Some(&to_channel())).await?;
    r.f.db.close().await;
    Ok(())
}

/// Two moves were prepared at one revision. After the first one succeeded the
/// second is stale, although Game has not published the new revision yet.
#[tokio::test]
async fn postgres_placement_waits_for_the_settled_revision() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let (requester, approver) = (f.staff(103).await?, f.staff(104).await?);
    let moving = to_world();
    let first = submit(&r, requester, Some(&moving)).await?;
    let second = submit(&r, requester, Some(&to_channel())).await?;
    for id in [first, second] {
        r.publish("Test Character", 8).await?;
        previewed(f, requester, id).await?;
    }
    r.publish("Test Character", 8).await?;
    advance_test(&f.service, approver, first, Action::Approve).await?;
    f.claim(first).await?;
    assert_eq!(f.post(first, moved(f, &moving), Value::Null).await?, 200);
    assert_eq!(f.service.placement_hold(f.character).await?, None);
    r.publish("Test Character", 8).await?;
    assert!(matches!(
        advance_test(&f.service, approver, second, Action::Approve).await,
        Err(CommandError::Unpublished)
    ));
    assert!(matches!(
        submit(&r, requester, Some(&to_channel())).await,
        Err(CommandError::Unpublished)
    ));
    r.publish("Test Character", 9).await?;
    assert!(matches!(
        advance_test(&f.service, approver, second, Action::Approve).await,
        Err(CommandError::Store(Error::Conflict))
    ));
    assert_eq!(
        r.reasons().await?,
        [
            "correction_unpublished",
            "correction_unpublished",
            "conflict"
        ]
    );
    assert!(f.store.get(second).await?.is_none());
    let current = PlacementInput {
        expected_revision: 9,
        ..to_channel()
    };
    submit_at(&r, requester, Some(&current), 9).await?;
    r.f.db.close().await;
    Ok(())
}

/// A placement and another correction of the character never run together.
#[tokio::test]
async fn postgres_placement_and_corrections_take_turns() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let (requester, approver) = (f.staff(105).await?, f.staff(106).await?);
    let placed = submit(&r, requester, Some(&to_world())).await?;
    previewed(f, requester, placed).await?;
    let dressed = correct(&r, requester, catalog::OUTFIT, Some(outfit())).await?;
    let named = r.preview(requester, &rename("Aldric", 8)).await?;
    advance_test(&f.service, requester, named, staff_reason()).await?;
    r.game_preview(named).await?;
    r.publish("Test Character", 8).await?;
    advance_test(&f.service, requester, named, Action::Execute).await?;
    let approve = || advance_test(&f.service, approver, placed, Action::Approve);
    assert!(matches!(approve().await, Err(CommandError::CorrectionOpen)));
    f.claim(named).await?;
    assert!(matches!(approve().await, Err(CommandError::CorrectionOpen)));
    assert!(f.store.get(placed).await?.is_none());
    // Game refused the rename, so the revision is still the one named.
    assert_eq!(f.refuse(named, "CHAR_CMD_NAME_UNAVAILABLE").await?, 200);
    r.publish("Test Character", 8).await?;
    approve().await?;

    assert!(matches!(
        r.preview(requester, &rename("Aldric", 8)).await,
        Err(CommandError::CorrectionOpen)
    ));
    assert!(matches!(
        advance_test(&f.service, requester, dressed, staff_reason()).await,
        Err(CommandError::CorrectionOpen)
    ));
    assert_eq!(r.reasons().await?, ["correction_open"; 4]);
    assert!(f.store.get(dressed).await?.is_none());
    f.claim(placed).await?;
    assert_eq!(f.refuse(placed, "ADM_BUSY").await?, 200);
    r.publish("Test Character", 8).await?;
    advance_test(&f.service, requester, dressed, staff_reason()).await?;
    r.f.db.close().await;
    Ok(())
}

/// A rename that was sent and timed out may have changed the character. A
/// placement waits until the publication covers the time it could run in.
#[tokio::test]
async fn postgres_placement_waits_for_a_timed_out_rename() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let r = Published::open().await?;
    let f = &r.f;
    let (requester, approver) = (f.staff(107).await?, f.staff(108).await?);
    let placed = submit(&r, requester, Some(&to_world())).await?;
    previewed(f, requester, placed).await?;
    let named = r.preview(requester, &rename("Aldric", 8)).await?;
    advance_test(&f.service, requester, named, staff_reason()).await?;
    r.game_preview(named).await?;
    r.publish("Test Character", 8).await?;
    advance_test(&f.service, requester, named, Action::Execute).await?;
    f.claim(named).await?;
    run_out(f, named).await?;

    // The last publication ends within the second in which the rename expired.
    let lagging = sqlx::query(
        "UPDATE character_service_feed SET complete_through=(
             SELECT floor(extract(epoch FROM expires_at))::bigint
             FROM admin_control_requests WHERE request_id=$1) WHERE id=1",
    )
    .bind(named)
    .execute(&f.db.pool)
    .await?;
    assert_eq!(lagging.rows_affected(), 1);
    assert!(matches!(
        send_form(&r, requester, Some(&to_channel())).await,
        Err(CommandError::Unpublished)
    ));
    assert!(matches!(
        advance_test(&f.service, approver, placed, Action::Approve).await,
        Err(CommandError::Unpublished)
    ));
    assert_eq!(r.reasons().await?, ["correction_unpublished"; 2]);
    assert!(f.store.get(placed).await?.is_none());

    // A later publication still names the revision: the rename changed nothing.
    r.publish("Test Character", 8).await?;
    advance_test(&f.service, approver, placed, Action::Approve).await?;
    r.f.db.close().await;
    Ok(())
}
