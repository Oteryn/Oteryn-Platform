//! `stop` and `restart`: preview, second administrator, confirmation, signing.
use super::*;
use wire::{HostHash, Impact, Transition};

fn drained() -> TestResult<Transition> {
    Ok(Transition {
        drain_receipt: HostHash::parse(&"c".repeat(64)).ok_or("digest")?,
    })
}

fn transitions_on() -> TestResult<HashMap<&'static str, String>> {
    let mut map = settings_map()?;
    map.insert(config::TRANSITIONS_ENABLED, "true".into());
    Ok(map)
}

/// What the host reports for the dry run `envelope`.
fn impact(envelope: &Envelope) -> TestResult<Impact> {
    let mut impact = Impact {
        command_id: envelope.command_id.clone(),
        host_id: envelope.host_id.clone(),
        node_id: envelope.node_id.clone(),
        action: envelope.action,
        delegation: (),
        environment: envelope.environment,
        expected_revision: HostHash::parse(&"d".repeat(64)).ok_or("digest")?,
        affected_world_id: Some("world-test".into()),
        active_sessions: 7,
        expires_at: envelope.not_before + wire::PREVIEW_SECONDS,
        digest: HostHash::parse(&"0".repeat(64)).ok_or("digest")?,
    };
    impact.digest = impact.calculated_digest().ok_or("digest")?;
    Ok(impact)
}

fn with_impact(
    envelope: &Envelope,
    status: ReceiptStatus,
    impact: Option<Impact>,
) -> TestResult<String> {
    let bare = receipt(envelope, status, None, SUPERVISOR_SEED)?;
    let (mut receipt, _) = wire::decode_receipt(bare.as_bytes()).ok_or("receipt")?;
    receipt.impact = impact;
    sign_receipt(receipt, SUPERVISOR_SEED)
}

impl Db {
    fn authority(&self) -> Authorizer<PortalIdentity> {
        Authorizer::new(
            self.pool.clone(),
            PortalIdentity::configured_from(self.pool.clone(), &|_| None),
        )
    }

    /// Ask for a preview, answer it as the host would and return what staff see.
    async fn previewed(
        &self,
        settings: &Settings,
        requester: CheckContext,
        action: Action,
    ) -> TestResult<store::Preview> {
        self.request(settings, requester, action, None).await?;
        let envelope = self.collect(settings).await?;
        let body = with_impact(
            &envelope,
            ReceiptStatus::Succeeded,
            Some(impact(&envelope)?),
        )?;
        store::receive(&self.pool, settings, body.as_bytes()).await?;
        Ok(self.preview(settings).await?.ok_or("no preview")?)
    }

    async fn preview(&self, settings: &Settings) -> TestResult<Option<store::Preview>> {
        Ok(
            store::overview(&self.pool, &settings.host_id, &settings.node_id)
                .await?
                .preview,
        )
    }

    async fn approve(
        &self,
        settings: &Settings,
        approver: CheckContext,
        preview: &store::Preview,
    ) -> Result<(), Error> {
        store::approve(
            &self.pool,
            &self.authority(),
            approver,
            settings,
            &preview.command_id,
            &preview.digest,
        )
        .await
    }

    async fn execute(
        &self,
        settings: &Settings,
        requester: CheckContext,
        preview: &store::Preview,
        confirmation: Option<&str>,
    ) -> Result<String, Error> {
        store::execute(
            &self.pool,
            &self.authority(),
            requester,
            settings,
            store::Execution {
                preview_id: &preview.command_id,
                digest: &preview.digest,
                confirmation,
            },
        )
        .await
    }

    /// Two administrators with a fresh step-up each.
    async fn pair(&self) -> TestResult<(CheckContext, CheckContext)> {
        let (first, second) = (self.account(true).await?, self.account(true).await?);
        self.step_up(first).await?;
        self.step_up(second).await?;
        Ok((first, second))
    }
}

#[test]
fn transition_vectors_are_byte_compatible_and_need_every_control() -> TestResult {
    let keys: Value = serde_json::from_str(include_str!("../fixtures/test-keys.json"))?;
    let seed = u8::try_from(keys["ops_seed_byte"].as_u64().ok_or("seed")?)?;
    let signing = SigningKey::from_bytes(&[seed; 32]);
    for source in [
        include_str!("../fixtures/stop-valid.json"),
        include_str!("../fixtures/restart-valid.json"),
        include_str!("../fixtures/requester-as-approver-invalid.json"),
        include_str!("../fixtures/same-admin-twice-invalid.json"),
        include_str!("../fixtures/missing-second-approval-invalid.json"),
        include_str!("../fixtures/missing-step-up-invalid.json"),
    ] {
        let vector: Value = serde_json::from_str(source)?;
        let envelope: Envelope = serde_json::from_value(vector["envelope"].clone())?;
        assert_eq!(serde_json::to_value(&envelope)?, vector["envelope"]);
        let mut signed = envelope.clone();
        signed.signature = String::new();
        wire::sign(&mut signed, &signing)?;
        assert_eq!(signed.signature, envelope.signature);
        assert!(!wire::is_direct(&envelope));
        let answer = if wire::is_controlled(&envelope) {
            "valid"
        } else {
            "control-missing"
        };
        assert_eq!(vector["expected"], answer, "{source}");
    }
    let vector: Value = serde_json::from_str(include_str!("../fixtures/stop-valid.json"))?;
    let valid: Envelope = serde_json::from_value(vector["envelope"].clone())?;
    let changed = |change: &dyn Fn(&mut Envelope)| {
        let mut envelope = valid.clone();
        change(&mut envelope);
        wire::is_controlled(&envelope)
    };
    assert!(!changed(&|e| e.controls.preview_digest = None));
    assert!(!changed(
        &|e| e.controls.target_confirmation = Some("node-other".into())
    ));
    assert!(changed(
        &|e| e.controls.step_up_at = Some(e.not_before - 300)
    ));
    assert!(!changed(
        &|e| e.controls.step_up_at = Some(e.not_before - 301)
    ));
    assert!(!changed(&|e| e.controls.step_up_at = Some(e.not_before + 1)));
    for (age, accepted) in [(1800, true), (1801, false)] {
        assert_eq!(
            changed(&|e| {
                let at = e.not_before - age;
                for approval in &mut e.controls.approvals {
                    approval.approved_at = at;
                }
            }),
            accepted,
            "{age}"
        );
    }
    // A dry run needs the step-up only, and must not claim the other controls.
    assert!(!changed(&|e| e.dry_run = true));
    assert!(changed(&|e| {
        e.dry_run = true;
        e.controls.approvals.clear();
        e.controls.preview_digest = None;
        e.controls.target_confirmation = None;
    }));
    // The drain receipt is one closed, lowercase digest.
    for arguments in [
        json!({}),
        json!({ "drain_receipt": null }),
        json!({ "drain_receipt": "A".repeat(64) }),
        json!({ "drain_receipt": "a".repeat(63) }),
        json!({ "drain_receipt": "a".repeat(64), "force": true }),
    ] {
        let mut envelope = vector["envelope"].clone();
        envelope["action"]["arguments"] = arguments;
        assert!(serde_json::from_value::<Envelope>(envelope).is_err());
    }
    assert!(Action::parse("stop").is_none());
    assert!(Action::stored("stop", None).is_none());
    assert!(Action::stored("start", Some(drained()?.drain_receipt)).is_none());
    Ok(())
}

#[test]
fn an_impact_belongs_to_a_successful_receipt_and_matches_its_digest() -> TestResult {
    let mut envelope = direct_start()?;
    envelope.action = Action::Stop(drained()?);
    let good = with_impact(
        &envelope,
        ReceiptStatus::Succeeded,
        Some(impact(&envelope)?),
    )?;
    let (decoded, value) = wire::decode_receipt(good.as_bytes()).ok_or("receipt")?;
    assert_eq!(serde_json::to_value(&decoded)?, value);
    for (member, changed) in [
        ("active_sessions", json!(8)),
        ("affected_world_id", Value::Null),
        ("affected_world_id", json!("world other")),
        ("expected_revision", json!("e".repeat(64))),
        ("digest", json!("e".repeat(64))),
        ("delegation", json!({})),
        ("note", json!("extra")),
    ] {
        let mut document = value.clone();
        document["impact"][member] = changed;
        assert!(
            wire::decode_receipt(&serde_json::to_vec(&document)?).is_none(),
            "{member}"
        );
    }
    let failed = with_impact(&envelope, ReceiptStatus::Failed, Some(impact(&envelope)?))?;
    assert!(wire::decode_receipt(failed.as_bytes()).is_none());
    Ok(())
}

#[test]
fn transitions_have_their_own_switch() -> TestResult {
    assert!(!ready(&config_of(&settings_map()?))?.transitions);
    let mut map = transitions_on()?;
    assert!(ready(&config_of(&map))?.transitions);
    map.insert(config::TRANSITIONS_ENABLED, "yes".into());
    assert!(!ready(&config_of(&map))?.transitions);
    map.insert(config::TRANSITIONS_ENABLED, "true".into());
    map.insert("OTERYN_ENV", "production".into());
    assert!(matches!(config_of(&map), Config::Refused));
    Ok(())
}

#[tokio::test]
async fn an_approved_preview_becomes_one_signed_command() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = config_of(&transitions_on()?);
    let settings = ready(&config)?;
    let (requester, approver) = db.pair().await?;
    for action in [Action::Stop(drained()?), Action::Restart(drained()?)] {
        db.request(settings, requester, action, None).await?;
        let dry_run = db.collect(settings).await?;
        assert!(dry_run.dry_run && wire::is_controlled(&dry_run));
        assert_eq!(dry_run.action, action);
        let answer = with_impact(&dry_run, ReceiptStatus::Succeeded, Some(impact(&dry_run)?))?;
        // The whole route takes the nested preview, not only the store.
        let routes = router(&transitions_on()?, db.pool.clone())?;
        let (status, _) = post(&routes, RELAY, RECEIPTS, answer).await?;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let preview = db.preview(settings).await?.ok_or("no preview")?;
        assert_eq!(preview.requester, requester.account);
        assert_eq!(preview.affected_world_id.as_deref(), Some("world-test"));
        assert_eq!(preview.active_sessions, 7);

        assert!(matches!(
            db.execute(settings, requester, &preview, Some("node-test"))
                .await,
            Err(Error::ApprovalMissing)
        ));
        db.approve(settings, approver, &preview).await?;
        db.execute(settings, requester, &preview, Some("node-test"))
            .await?;
        let real = db.collect(settings).await?;
        assert!(!real.dry_run && wire::is_controlled(&real));
        assert_ne!(real.command_id, dry_run.command_id);
        assert_eq!((real.seq, real.action), (dry_run.seq + 1, action));
        assert_eq!(real.controls.requester, requester.account.to_string());
        assert_eq!(real.controls.reason, dry_run.controls.reason);
        let [approval] = real.controls.approvals.as_slice() else {
            return Err("one approval".into());
        };
        assert_eq!(approval.admin_id, approver.account.to_string());
        assert_eq!(
            real.controls.preview_digest.map(String::from),
            Some(preview.digest.clone())
        );
        assert!(i64::try_from(real.expires_at)? <= preview.expires_at);
        assert!(wire::signature_valid(
            &real,
            &real.signature,
            &settings.ops_key.verifying_key()
        ));

        // The preview is spent, and a real run never brings another one.
        assert!(db.preview(settings).await?.is_none());
        let echoed = with_impact(&real, ReceiptStatus::Succeeded, Some(impact(&real)?))?;
        assert!(matches!(
            store::receive(&db.pool, settings, echoed.as_bytes()).await,
            Err(Error::Mismatch)
        ));
        let done = receipt(&real, ReceiptStatus::Succeeded, None, SUPERVISOR_SEED)?;
        store::receive(&db.pool, settings, done.as_bytes()).await?;
        assert!(matches!(
            db.execute(settings, requester, &preview, Some("node-test"))
                .await,
            Err(Error::PreviewStale)
        ));
    }
    assert_eq!(db.audit_count("admin.host.preview.approved").await?, 2);
    db.close().await
}

#[tokio::test]
async fn the_second_administrator_cannot_be_the_first() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = config_of(&transitions_on()?);
    let settings = ready(&config)?;
    let (requester, approver) = db.pair().await?;
    let outsider = db.account(false).await?;
    db.step_up(outsider).await?;
    let not_confirmed = db.account(true).await?;
    let preview = db
        .previewed(settings, requester, Action::Stop(drained()?))
        .await?;
    assert!(matches!(
        db.approve(settings, requester, &preview).await,
        Err(Error::OwnApproval)
    ));
    assert!(matches!(
        db.approve(settings, outsider, &preview).await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        db.approve(settings, not_confirmed, &preview).await,
        Err(Error::StepUp)
    ));
    let mut other = preview.clone();
    other.digest = "e".repeat(64);
    assert!(matches!(
        db.approve(settings, approver, &other).await,
        Err(Error::PreviewStale)
    ));
    // The database refuses the same person too.
    for table in [
        "admin_host_lifecycle_previews",
        "admin_host_lifecycle_commands",
    ] {
        let statement = format!(
            "UPDATE {table} SET approval_id='own',approver=requester,approved_at=1
              WHERE command_id=$1"
        );
        assert!(
            sqlx::query(sqlx::AssertSqlSafe(statement))
                .bind(&preview.command_id)
                .execute(&db.pool)
                .await
                .is_err(),
            "{table}"
        );
    }

    db.approve(settings, approver, &preview).await?;
    assert!(matches!(
        db.approve(settings, approver, &preview).await,
        Err(Error::Conflict)
    ));
    // Neither the approver nor a wrong confirmation runs it.
    assert!(matches!(
        db.execute(settings, approver, &preview, Some("node-test"))
            .await,
        Err(Error::Denied)
    ));
    for confirmation in [None, Some("node-other")] {
        assert!(matches!(
            db.execute(settings, requester, &preview, confirmation)
                .await,
            Err(Error::Confirmation)
        ));
    }
    // An ended preview allows nothing, approved or not.
    sqlx::query("UPDATE admin_host_lifecycle_previews SET expires_at=0")
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        db.execute(settings, requester, &preview, Some("node-test"))
            .await,
        Err(Error::PreviewStale)
    ));
    assert_eq!(db.audit_count("admin.host.command.signed").await?, 1);
    db.close().await
}

#[tokio::test]
async fn nothing_is_signed_once_a_control_is_gone() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let on = config_of(&transitions_on()?);
    let settings = ready(&on)?;
    let off = config_of(&settings_map()?);
    let off = ready(&off)?;
    let (requester, approver) = db.pair().await?;
    let stop = Action::Stop(drained()?);

    assert!(matches!(
        db.request(off, requester, stop, None).await,
        Err(Error::Unavailable)
    ));
    let unproven = db.account(true).await?;
    assert!(matches!(
        db.request(settings, unproven, stop, None).await,
        Err(Error::StepUp)
    ));

    // The switch goes off between the request and the poll.
    db.request(settings, requester, stop, None).await?;
    assert!(store::pending(&db.pool, off).await?.is_none());
    assert_eq!(db.latest_state().await?, "withdrawn");

    // The step-up grows too old before the relay asks.
    db.request(settings, requester, stop, None).await?;
    sqlx::query(
        "UPDATE admin_host_lifecycle_commands SET step_up_at=step_up_at-400
          WHERE state='requested'",
    )
    .execute(&db.pool)
    .await?;
    assert!(store::pending(&db.pool, settings).await?.is_none());

    // The preview ends, or the approver loses the role, after the confirmation.
    for change in [
        "UPDATE admin_host_lifecycle_previews SET expires_at=0",
        "DELETE FROM account_roles WHERE account_id=(SELECT approver
           FROM admin_host_lifecycle_commands WHERE state='requested')",
    ] {
        let preview = db.previewed(settings, requester, stop).await?;
        db.approve(settings, approver, &preview).await?;
        db.execute(settings, requester, &preview, Some("node-test"))
            .await?;
        sqlx::query(change).execute(&db.pool).await?;
        assert!(store::pending(&db.pool, settings).await?.is_none());
    }
    // Only the two previews were ever signed.
    assert_eq!(db.audit_count("admin.host.command.signed").await?, 2);
    assert_eq!(db.audit_count("admin.host.command.withdrawn").await?, 4);
    db.close().await
}

#[tokio::test]
async fn a_preview_must_answer_its_own_dry_run() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = config_of(&transitions_on()?);
    let settings = ready(&config)?;
    let (requester, _) = db.pair().await?;
    db.request(settings, requester, Action::Stop(drained()?), None)
        .await?;
    let envelope = db.collect(settings).await?;
    let mut wrong = vec![None];
    for change in [
        (|i: &mut Impact| i.node_id = "node-other".into()) as fn(&mut Impact),
        |i| i.command_id = "another-command".into(),
        |i| i.environment = wire::Environment::Production,
        |i| i.expires_at += 1,
        |i| {
            if let Action::Stop(arguments) = i.action {
                i.action = Action::Restart(arguments);
            }
        },
    ] {
        let mut impact = impact(&envelope)?;
        change(&mut impact);
        impact.digest = impact.calculated_digest().ok_or("digest")?;
        wrong.push(Some(impact));
    }
    for impact in wrong {
        let body = with_impact(&envelope, ReceiptStatus::Succeeded, impact)?;
        assert!(matches!(
            store::receive(&db.pool, settings, body.as_bytes()).await,
            Err(Error::Mismatch)
        ));
    }
    assert!(db.preview(settings).await?.is_none());
    // A refused dry run is a final answer without a preview.
    let failed = receipt(
        &envelope,
        ReceiptStatus::Failed,
        Some(HostError::PreconditionFailed),
        SUPERVISOR_SEED,
    )?;
    store::receive(&db.pool, settings, failed.as_bytes()).await?;
    assert!(db.preview(settings).await?.is_none());
    db.close().await
}

#[tokio::test]
async fn a_withdrawn_stop_blocks_the_next_effect_until_the_host_reports() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = config_of(&transitions_on()?);
    let settings = ready(&config)?;
    let (requester, approver) = db.pair().await?;
    let stop = Action::Stop(drained()?);
    // A dry run that never answers leaves nothing unknown.
    db.request(settings, requester, stop, None).await?;
    let dry_run = db.collect(settings).await?;
    db.lapse().await?;
    db.withdraw(settings, requester, &dry_run.command_id)
        .await?;
    let preview = db.previewed(settings, requester, stop).await?;
    db.approve(settings, approver, &preview).await?;
    db.execute(settings, requester, &preview, Some("node-test"))
        .await?;
    let real = db.collect(settings).await?;
    db.lapse().await?;
    db.withdraw(settings, requester, &real.command_id).await?;
    assert!(matches!(
        db.request(settings, requester, START, Some("node-test"))
            .await,
        Err(Error::Unresolved)
    ));
    let late = receipt(&real, ReceiptStatus::Succeeded, None, SUPERVISOR_SEED)?;
    store::receive(&db.pool, settings, late.as_bytes()).await?;
    db.request(settings, requester, START, Some("node-test"))
        .await?;
    db.close().await
}

#[tokio::test]
async fn the_page_shows_the_preview_and_takes_the_second_approval() -> TestResult {
    let Some(db) = Db::open().await? else {
        return Ok(());
    };
    let config = Arc::new(config_of(&transitions_on()?));
    let settings = ready(&config)?;
    let (requester, approver) = db.pair().await?;
    // Switched off, the page does not mention the actions and refuses them.
    let switched_off = page_app(&db, Arc::new(config_of(&settings_map()?)), approver.account);
    let mut other = Browser::default();
    assert!(
        !other
            .open(&switched_off)
            .await?
            .contains("Stop and restart")
    );
    let stop = "verb=stop&reason=maintenance&confirmation=node-test";
    assert_eq!(
        other.submit(&switched_off, PAGE, stop.into(), true).await?,
        StatusCode::BAD_REQUEST
    );

    // Switched on, they stay unavailable: no contract brings the drain receipt.
    let app = page_app(&db, config.clone(), approver.account);
    let mut browser = Browser::default();
    let html = browser.open(&app).await?;
    assert!(html.contains("Stop and restart are unavailable."));
    assert!(!html.contains("value=\"stop\"") && !html.contains("value=\"approve\""));
    for body in [
        stop.to_owned(),
        format!("{stop}&drain_receipt={}", "c".repeat(64)),
    ] {
        assert_eq!(
            browser.submit(&app, PAGE, body, true).await?,
            StatusCode::CONFLICT
        );
    }
    assert_eq!(db.audit_count("admin.host.command.requested").await?, 0);

    let preview = db
        .previewed(settings, requester, Action::Stop(drained()?))
        .await?;
    // Without a step-up of the approver's own there is no button.
    let html = browser.open(&app).await?;
    assert!(html.contains("world-test") && html.contains(&preview.digest));
    assert!(!html.contains("value=\"approve\""));
    let form = |verb: &str| {
        format!(
            "verb={verb}&preview_id={}&preview_digest={}",
            preview.command_id, preview.digest
        )
    };
    assert_eq!(
        browser.submit(&app, PAGE, form("approve"), true).await?,
        StatusCode::FORBIDDEN
    );
    sqlx::query(
        "UPDATE web_sessions SET data=data || jsonb_build_object('admin_control_step_up',
           jsonb_build_object('account',account_id::text,
             'step_up_at',floor(extract(epoch FROM clock_timestamp()))::bigint))
         WHERE account_id=$1",
    )
    .bind(approver.account)
    .execute(&db.pool)
    .await?;
    let html = browser.open(&app).await?;
    assert!(html.contains("value=\"approve\"") && !html.contains("value=\"execute\""));
    assert_eq!(
        browser
            .submit(&app, PAGE, "verb=approve".into(), true)
            .await?,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        browser.submit(&app, PAGE, form("approve"), true).await?,
        StatusCode::SEE_OTHER
    );
    let approved = db.preview(settings).await?.ok_or("no preview")?;
    assert_eq!(approved.approver, Some(approver.account));
    // The approver cannot confirm it either.
    let confirm = format!("{}&confirmation=node-test", form("execute"));
    assert_eq!(
        browser.submit(&app, PAGE, confirm, true).await?,
        StatusCode::FORBIDDEN
    );
    let html = browser.open(&app).await?;
    assert!(!html.contains("value=\"approve\"") && !html.contains("value=\"execute\""));
    db.close().await
}
