use super::{canonical, signer};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use ed25519_dalek::{Signature, Signer, SigningKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const PLATFORM: u8 = 0x11;
const AGENT_A: u8 = 0x22;
const AGENT_B: u8 = 0x33;
const CONTROL: u8 = 0x44;
const COMPLETED: &str = "2026-11-05T12:00:00Z";
const ATTESTED: &str = "2026-11-05T12:00:10Z";
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

macro_rules! fixture {
    ($name:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!("fixtures/gpo0/", $name, ".json")))?
    };
}

fn uuid(suffix: u8) -> String {
    format!("019a5620-0000-7000-8000-{suffix:012x}")
}

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn bytes(value: &Value) -> TestResult<Vec<u8>> {
    Ok(canonical::encode_wire(value)?)
}

fn hash(value: &Value) -> TestResult<String> {
    Ok(B64.encode(Sha256::digest(bytes(value)?)))
}

// Fixture key IDs are outside deployed KeyRing policy. Use the same signed
// bytes primitive and Ed25519 implementation without registering those keys.
fn sign(mut value: Value, seed: u8) -> TestResult<Value> {
    value["signature"] = json!("");
    value["signature"] = json!(
        B64.encode(
            key(seed)
                .sign(&signer::adm_x1_signing_bytes(&value)?)
                .to_bytes()
        )
    );
    Ok(value)
}

fn verify(value: &Value, seed: u8) -> TestResult<()> {
    let encoded: String = serde_json::from_value(value["signature"].clone())?;
    let signature = Signature::from_slice(&B64.decode(encoded)?)?;
    Ok(key(seed)
        .verifying_key()
        .verify_strict(&signer::adm_x1_signing_bytes(value)?, &signature)?)
}

fn signed_eq(label: &str, computed: &Value, published: &Value) {
    assert_eq!(
        computed["signature"], published["signature"],
        "{label}.signature (computed, published)"
    );
    assert_eq!(computed, published, "{label} (computed, published)");
}

fn fixture_request(mut request: Value) -> TestResult<Value> {
    request["signer_key_id"] = json!("fixture-platform");
    sign(request, PLATFORM)
}

fn frame(
    dispatch: &str,
    suffix: u8,
    request: &Value,
    route: &str,
    kind: &str,
    payload: &Value,
) -> TestResult<Value> {
    Ok(json!({
        "contract": "oteryn.admin-delivery-disposition.v1",
        "dispatch_ref": dispatch,
        "disposition_id": uuid(suffix),
        "request_id": request["request_id"],
        "admin_operation_id": request["admin_operation_id"],
        "request_fingerprint": hash(request)?,
        "route": route,
        "kind": kind,
        "payload": payload,
        "recorded_at": ATTESTED,
    }))
}

fn publication(frame: &Value, agent: &str, epoch: u8, seed: u8, published: &Value) -> TestResult {
    let proof = sign(
        json!({
            "contract": "oteryn.admin-publication.v1",
            "purpose": "disposition",
            "dispatch_ref": frame["dispatch_ref"],
            "request_fingerprint": frame["request_fingerprint"],
            "route": frame["route"],
            "body_sha256": hash(frame)?,
            "publisher_agent_id": agent,
            "publishing_epoch": epoch,
        }),
        seed,
    )?;
    let label = format!(
        "{} publication {agent}/{epoch} at {}",
        frame["dispatch_ref"], frame["recorded_at"]
    );
    signed_eq(&label, &proof, &published["proof"]);
    assert_eq!(
        json!(B64.encode(bytes(&proof)?)),
        published["header_base64url"],
        "{label}.header_base64url"
    );
    verify(&proof, seed)?;
    assert!(verify(&proof, CONTROL).is_err(), "{label}: wrong key");
    let mut malformed = proof;
    malformed["signature"] = json!("!");
    assert!(
        verify(&malformed, seed).is_err(),
        "{label}: malformed signature"
    );
    Ok(())
}

fn recovery(frame: &Value, published: &Value) -> TestResult {
    let statement = sign(
        json!({
            "contract": "oteryn.admin-disposition-recovery.v1",
            "dispatch_ref": frame["dispatch_ref"],
            "request_fingerprint": frame["request_fingerprint"],
            "route": frame["route"],
            "disposition_id": frame["disposition_id"],
            "body_sha256": hash(frame)?,
            "attested_at": ATTESTED,
            "signer_key_id": "fixture-control",
        }),
        CONTROL,
    )?;
    signed_eq(
        &format!("{} recovery", frame["dispatch_ref"]),
        &statement,
        published,
    );
    verify(&statement, CONTROL)?;
    assert!(verify(&statement, AGENT_B).is_err());
    let mut changed = statement;
    changed["disposition_id"] = json!(uuid(0x67));
    assert!(verify(&changed, CONTROL).is_err());
    Ok(())
}

#[test]
fn fixture_public_keys() {
    for (seed, published) in [
        (PLATFORM, "0EqyMnQrtKs6E2i9RhXk5tAiSrcaAWuvhSCjMsl3hzc"),
        (AGENT_A, "oJql9HpnWYAv-VX43C0qFKXJnSO-l_hkEn_5ODRVpPA"),
        (AGENT_B, "F8t5-ytBIPKx7GXkGY1uCLKOgT_rAeSkAIObheGAgM4"),
        (CONTROL, "11l5O7wTooGagnx2rbb7qKSa7gB_SfLQmS2ZuCWtLEg"),
    ] {
        assert_eq!(
            B64.encode(key(seed).verifying_key().to_bytes()),
            published,
            "seed {seed:02x}.public_key"
        );
    }
}

#[test]
fn collision_and_game_only_vectors() -> TestResult {
    let wire = fixture!("wire");
    let control = fixture!("control");
    let policy = fixture!("request");
    signed_eq("policy_original", &sign(policy.clone(), 7)?, &policy);
    assert_eq!(
        hash(&policy)?,
        "6IW9JxJnsrtz9Cc9ACmPp5zklyguuMXBWXcnvhlnOUs",
        "policy_original.request_fingerprint"
    );
    for (dispatch, nonce, suffix, fingerprint, frame_sha) in [
        (
            "701",
            0x51,
            0x61,
            "WyGt_KmDcz1HEUcKeNp_n3pYUvz7FNXeGW8hMHwIlxU",
            "jzw1z8XtGDTUV7ge5OnbL4W7rQxUkIaf89vPkpIKQAM",
        ),
        (
            "702",
            0x52,
            0x62,
            "UNht_IJx4v2G_NJNRk1d7zSBNS3tCIdSJHaCIjv1PXw",
            "fjVlFAyYxVzS_TUjgl-gxELIkEBtJU9yWQoYShRI9r8",
        ),
        (
            "703",
            0x53,
            0x63,
            "OzJHW1FtdrxJBV6E59bMiBTjhJDjcOoZ-WPjh-KvUzs",
            "pYMbTKiptJLVFr3pBT_yCcdZjgwcBM5hJTidsU3cGO0",
        ),
    ] {
        let published = &wire[dispatch];
        let mut request = policy.clone();
        request["nonce"] = json!(B64.encode([nonce; 16]));
        if dispatch == "701" {
            request = fixture_request(request)?;
            signed_eq(dispatch, &request, &published["request"]);
            let _: signer::RequestEnvelope = serde_json::from_value(request.clone())?;
        } else {
            let (field, value) = if dispatch == "702" {
                ("request_id", "bad-request")
            } else {
                ("admin_operation_id", "bad-operation")
            };
            request[field] = json!(value);
            request["signer_key_id"] = json!("fixture-platform");
            request["signature"] = published["request"]["signature"].clone();
            assert_eq!(
                request, published["request"],
                "{dispatch} synthetic envelope"
            );
            assert_eq!(published["scope"], "game_decode_only");
            assert!(
                serde_json::from_value::<signer::RequestEnvelope>(request.clone()).is_err(),
                "{dispatch} must fail Platform ADM decoding"
            );
        }
        verify(&request, PLATFORM)?;
        assert!(verify(&request, AGENT_A).is_err());
        assert_eq!(
            hash(&request)?,
            fingerprint,
            "{dispatch}.request_fingerprint"
        );
        let mut body = frame(
            dispatch,
            suffix,
            &request,
            "global",
            "binding_conflict",
            &json!({"code": "ADM_IDEMPOTENCY_CONFLICT"}),
        )?;
        assert_eq!(hash(&body)?, frame_sha, "{dispatch}.frame_sha256");
        assert_eq!(body, published["frame"], "{dispatch}.frame");
        if dispatch == "701" {
            publication(&body, "agent-a", 10, AGENT_A, &published["publication"][0])?;
            publication(&body, "agent-b", 11, AGENT_B, &published["publication"][1])?;
            recovery(
                &body,
                &control["recover_disposition"]["request"]["recovery"],
            )?;
            let ack = json!({
                "body_sha256": hash(&body)?, "dispatch_ref": dispatch,
                "disposition_id": body["disposition_id"], "status": "recorded",
            });
            assert_eq!(
                bytes(&ack)?,
                br#"{"body_sha256":"jzw1z8XtGDTUV7ge5OnbL4W7rQxUkIaf89vPkpIKQAM","dispatch_ref":"701","disposition_id":"019a5620-0000-7000-8000-000000000061","status":"recorded"}"#
            );
            assert_eq!(published["poll_item"]["request"], request);
            body["recorded_at"] = json!("2026-11-05T12:00:11Z");
            assert_eq!(
                hash(&body)?,
                "b8Y0AOHOBXuley0djpNNd-rTI2vbUa6Tu830BkIJFJU",
                "701 changed.frame_sha256"
            );
            assert_eq!(body, published["changed_bytes"]["frame"]);
            publication(&body, "agent-a", 10, AGENT_A, &published["changed_bytes"])?;
        }
    }
    Ok(())
}

fn world_request() -> TestResult<Value> {
    let mut request = fixture!("world.state.set-valid")["request"].clone();
    let id = uuid(0x21);
    let world = uuid(0x11);
    let revision = uuid(0x20);
    request["operation_version"] = json!(1);
    request["actor"]["admin_id"] = json!(uuid(0x24));
    request["actor"]["ip_hash"] = json!(format!("{:x}", Sha256::digest(b"192.0.2.1/32")));
    request["actor"]["session_ref"] = json!(format!("{:x}", Sha256::digest([0x24; 32])));
    request["target"]["world_id"] = json!(world);
    request["params"]["expected_revision"] = json!(revision);
    request["params"]["preview_digest"] =
        json!(hash(&json!([world, revision, "maintenance", []]))?);
    request["approvals"] = json!([{
        "approval_id": uuid(0x26), "admin_id": uuid(0x27), "approved_at": "2026-11-05T11:59:55Z",
    }]);
    request["request_id"] = json!(id);
    request["admin_operation_id"] = json!(id);
    request["nonce"] = json!(B64.encode(Uuid::parse_str(&id)?.as_bytes()));
    fixture_request(request)
}

fn world_receipt() -> TestResult<Value> {
    let mut receipt = fixture!("effect-ledger-committed")["evidence"]["receipt"].clone();
    receipt["operation_id"] = json!(uuid(0x21));
    assert_eq!(receipt["completed_at"], COMPLETED);
    Ok(receipt)
}

fn intent(request: &Value) -> TestResult<String> {
    let mut params: serde_json::Map<String, Value> =
        serde_json::from_value(request["params"].clone())?;
    let preview = params.remove("preview_digest");
    let effect = hash(&json!([
        "oteryn.adm-effect-intent.v1",
        request["operation"],
        request["operation_version"],
        request["actor"]["admin_id"],
        request["actor"]["permission"],
        request["reason"],
        request["risk_class"],
        request["target"],
        params,
    ]))?;
    hash(&json!([
        "oteryn.adm-effect-command.v1",
        effect,
        request["dry_run"],
        preview
    ]))
}

fn history(original: &Value, receipt: &Value, route: &str, kind: &str) -> TestResult<Value> {
    let evidence = sign(
        json!({
            "contract": "oteryn.admin-legacy-receipt-evidence.v1",
            "issuer": "platform/staging",
            "route": route,
            "original_request_id": original["request_id"],
            "admin_operation_id": original["admin_operation_id"],
            "original_request_fingerprint": hash(original)?,
            "intent_digest": intent(original)?,
            "original_agent_id": "agent-a",
            "original_owner_epoch": 10,
            "receipt_kind": kind,
            "receipt_sha256": hash(receipt)?,
            "attested_at": ATTESTED,
            "signer_key_id": "fixture-control",
        }),
        CONTROL,
    )?;
    verify(&evidence, CONTROL)?;
    assert!(verify(&evidence, AGENT_A).is_err());
    let mut tampered = evidence.clone();
    tampered["receipt_sha256"] = json!(hash(&Value::Null)?);
    assert!(verify(&tampered, CONTROL).is_err());
    Ok(json!({"evidence": evidence, "receipt_base64url": B64.encode(bytes(receipt)?)}))
}

fn check_replay(body: &Value, replay: &Value, published: &Value) -> TestResult {
    let evidence = &body["payload"]["evidence"];
    let label = format!("{} historical evidence", body["dispatch_ref"]);
    signed_eq(&label, evidence, &published["frame"]["payload"]["evidence"]);
    assert_eq!(body, &published["frame"]);
    assert_eq!(replay, &published["poll_item"]["request"]);
    let history = &published["poll_item"]["history"];
    assert_eq!(
        body["payload"]["receipt_base64url"],
        history["receipt_base64url"]
    );
    assert_eq!(evidence, &history["evidence"]);
    let digest = json!(hash(evidence)?);
    assert_eq!(digest, history["grant"]["history_ref"]);
    assert_eq!(digest, published["poll_item"]["assignment"]["history_ref"]);
    Ok(())
}

#[test]
fn world_replay_and_bare_bridge() -> TestResult {
    let wire = fixture!("wire");
    let control = fixture!("control");
    let published = &wire["704"];
    let bare = &control["recover_bare_disposition"];
    let original = world_request()?;
    signed_eq(
        "world_original",
        &original,
        &published["historical_request"],
    );
    assert_eq!(
        hash(&original)?,
        "-I_n414WwTBIh5OENBLjUBRKWolpN5ZDscIe54ylj1M",
        "world_original.request_fingerprint"
    );
    assert_eq!(
        original,
        control["lookup_bare_issuance"]["response"]["request"]
    );
    assert_eq!(
        published["historical_signing_audit"],
        json!({
            "actor": uuid(0x24), "action": "admin.control.phase2.signed",
            "target": uuid(0x21), "request_id": uuid(0x21), "before": null, "after": null,
        })
    );

    let id = uuid(0x31);
    let mut replay = original.clone();
    replay["request_id"] = json!(id);
    replay["nonce"] = json!(B64.encode(Uuid::parse_str(&id)?.as_bytes()));
    let replay = fixture_request(replay)?;
    signed_eq("world_replay", &replay, &published["request"]);
    assert_eq!(
        hash(&replay)?,
        "guQbX9lC-s21l48J_Lyp7Yq0rhDrYgJEmOBu2Dk4J8U",
        "world_replay.request_fingerprint"
    );
    assert_eq!(
        intent(&original)?,
        "bPFBrq_imZuuUwWpTwTDvLphESvI34rp0Ner3z_l7i4",
        "world_original.intent_digest"
    );
    assert_eq!(intent(&original)?, intent(&replay)?);

    let route = format!("world/{}", uuid(0x11));
    let receipt = world_receipt()?;
    assert_eq!(
        hash(&receipt)?,
        "QRs0Z1LwqTKoAPjU29_XgjxSzNBHWHA_dzB99uKdjwY",
        "world_original.receipt_sha256"
    );
    let history = history(&original, &receipt, &route, "node_receipt")?;
    let history_ref = hash(&history["evidence"])?;
    assert_eq!(
        history_ref, "soLWacgvCVaGTEpuZjiTPd_maWKi499KD6Z_Bwn-Xbw",
        "world_replay.signed_evidence_sha256"
    );
    let body = frame("704", 0x64, &replay, &route, "historical_replay", &history)?;
    assert_eq!(
        hash(&body)?,
        "jzBj70k_ka9_FC1saqkgqwgjFhvJ_LGMuN-IQOY2UXw",
        "704.frame_sha256"
    );
    check_replay(&body, &replay, published)?;
    publication(&body, "agent-b", 11, AGENT_B, &published["publication"][0])?;

    let continuation = sign(
        json!({
            "contract": "oteryn.admin-ingress-continuation.v1", "dispatch_ref": "704",
            "request_fingerprint": hash(&replay)?, "history_ref": history_ref, "route": route,
            "original_agent_id": "agent-a", "original_owner_epoch": 10, "publisher_agent_id": "agent-b",
            "publishing_epoch": 11, "admission_generation": 7,
            "attested_at": ATTESTED, "signer_key_id": "fixture-control",
        }),
        CONTROL,
    )?;
    signed_eq(
        "704 ingress continuation",
        &continuation,
        &control["continue_ingress"]["request"]["ingress"],
    );
    for kind in ["attest_receipt", "bridge_bare_delivery"] {
        let request = &control[kind]["request"];
        assert_eq!(history["evidence"], request["evidence"], "{kind}.evidence");
        assert_eq!(
            history["receipt_base64url"], request["receipt_base64url"],
            "{kind}.receipt_base64url"
        );
    }

    let install = sign(
        json!({
            "contract": "oteryn.admin-install-confirmation.v1", "environment": "staging",
            "authority_revision": 1, "admission_generation": 7,
            "attested_at": ATTESTED, "signer_key_id": "fixture-control",
        }),
        CONTROL,
    )?;
    signed_eq(
        "install confirmation",
        &install,
        &control["confirm_install"]["request"]["install"],
    );

    let dispatch_digest = hash(&json!([
        "oteryn.admin-bare-recovery-target.v1",
        original["operation"],
        original["operation_version"],
        original["params"],
        original["target"]["world_id"],
    ]))?;
    assert_eq!(
        dispatch_digest, "3A50g3NzAPEVEWJqewbhxRCv_fbEonoJ5UKeUF3a6sY",
        "706.dispatch_digest"
    );
    let created_at = "2026-11-05T12:01:00Z";
    let expires_at =
        time::OffsetDateTime::parse(created_at, &time::format_description::well_known::Rfc3339)?
            + time::Duration::seconds(300);
    let mut authorization = json!({
        "id": uuid(0x72), "admin_id": uuid(0x25), "request_id": uuid(0x21),
        "dispatch_digest": dispatch_digest, "capability": original["actor"]["permission"],
        "created_at": created_at, "expires_at": expires_at.format(&time::format_description::well_known::Rfc3339)?,
        "consumed_at": null, "session_id": "fixture-recovery-session",
    });
    assert_eq!(authorization, bare["authorization"]);
    authorization["consumed_at"] = json!("2026-11-05T12:01:10Z");
    assert_eq!(authorization, bare["authorization_after"]);
    assert_eq!(authorization["consumed_at"], bare["db_now"]);
    assert_eq!(
        authorization["id"],
        bare["handler_request"]["authorization_id"]
    );

    let body = frame(
        "706",
        0x66,
        &original,
        &route,
        "historical_replay",
        &history,
    )?;
    assert_eq!(
        hash(&body)?,
        "v0vk__GpaMnAyAQ6SlvOwEVDZrUMM0aHbjIXB_1QpsQ",
        "706.frame_sha256"
    );
    assert_eq!(body, bare["frame"]);
    recovery(&body, &bare["request"]["recovery"])?;
    assert_eq!(
        bare["request"]["recovery"],
        bare["handler_request"]["recovery"]
    );
    publication(&body, "agent-b", 11, AGENT_B, &bare["publication"])?;
    Ok(())
}

#[test]
fn ban_replay() -> TestResult {
    let wire = fixture!("wire");
    let published = &wire["705"];
    let original = fixture_request(fixture!("sanction.ban.account-valid")["request"].clone())?;
    signed_eq("ban_original", &original, &published["historical_request"]);
    assert_eq!(
        hash(&original)?,
        "R9Atu-RYu4kSa-uK0dhJS1myHph7kuoIgzMtrn8fWm4",
        "ban_original.request_fingerprint"
    );
    let mut replay = original.clone();
    replay["request_id"] = json!(uuid(0x32));
    replay["nonce"] = json!(B64.encode([0x55; 16]));
    let replay = fixture_request(replay)?;
    signed_eq("ban_replay", &replay, &published["request"]);
    assert_eq!(
        hash(&replay)?,
        "sO_2VuNQwdjkZMI6F2qLglJ24-3dINnW7uPB15m1q0Y",
        "ban_replay.request_fingerprint"
    );
    assert_eq!(
        intent(&original)?,
        "tjdZWDKLS5WKu1KSwwxOgE0SbIT_H77fLO-4oGk5Auw",
        "ban_original.intent_digest"
    );
    assert_eq!(intent(&original)?, intent(&replay)?);

    let mut refusal = fixture!("succeeded");
    refusal["request_id"] = original["request_id"].clone();
    refusal["admin_operation_id"] = original["admin_operation_id"].clone();
    refusal["completed_at"] = json!(COMPLETED);
    refusal["agent_id"] = json!("agent-a");
    refusal["agent_build"] = json!("fixture");
    refusal["game_ledger_id"] = json!(uuid(0x33));
    refusal["status"] = json!("rejected");
    refusal["result"] = Value::Null;
    refusal["error"] =
        json!({"code":"ADM_TARGET_NOT_FOUND","message":"Target unavailable","retryable":false});
    let receipt = sign(refusal, AGENT_A)?;
    let encoded: String =
        serde_json::from_value(published["frame"]["payload"]["receipt_base64url"].clone())?;
    let published_receipt = serde_json::from_slice(&B64.decode(encoded)?)?;
    signed_eq("ban_original refusal", &receipt, &published_receipt);
    assert_eq!(
        hash(&receipt)?,
        "aKljwBY6S_ztc5Zf8TWDwXjzY7vcwJiYt7HQqXrbL8Q",
        "ban_original.receipt_sha256"
    );
    let history = history(&original, &receipt, "global", "agent_result")?;
    assert_eq!(
        hash(&history["evidence"])?,
        "251cfwhfmyBZoLBR0MPc5Lurz3rxWzH84Xsbwd2tDP8",
        "ban_replay.signed_evidence_sha256"
    );
    let body = frame(
        "705",
        0x65,
        &replay,
        "global",
        "historical_replay",
        &history,
    )?;
    assert_eq!(
        hash(&body)?,
        "5ibgVLHBPVkl-Y8hOiHXbAj3N5pFPowmcbAKUCHu92M",
        "705.frame_sha256"
    );
    check_replay(&body, &replay, published)?;
    publication(&body, "agent-a", 10, AGENT_A, &published["publication"][0])?;
    Ok(())
}

#[test]
fn recovery_sequence_and_bare_result_signatures() -> TestResult {
    let sequence = fixture!("recovery-sequences");
    assert_eq!(
        B64.encode(Sha256::digest(canonical::encode(&sequence)?)),
        "0XCpqQw0Ux1YmKpxItL85LCf5x2nFuBx68-xDW-eOxY",
        "recovery_sequences.jcs_sha256"
    );
    let prepared = &sequence["prepared_bare_post_requires_attested_receipt"];
    let receipt = world_receipt()?;
    let mut success = fixture!("succeeded");
    success["request_id"] = receipt["request_id"].clone();
    success["admin_operation_id"] = receipt["operation_id"].clone();
    success["game_ledger_id"] = receipt["ledger_id"].clone();
    success["completed_at"] = receipt["completed_at"].clone();
    success["result"] = receipt["result"]["result"].clone();
    success["effective_revision"] = receipt["operation_id"].clone();
    success["agent_id"] = json!("agent-a");
    success["agent_build"] = json!("fixture");
    assert_eq!(
        json!(hash(&success["result"])?),
        prepared["attested_result_sha256"]
    );

    let mut rejection = success.clone();
    rejection["status"] = json!("rejected");
    rejection["effective_revision"] = Value::Null;
    rejection["result"] = Value::Null;
    rejection["error"] =
        json!({"code":"ADM_PRECONDITION_FAILED","message":"Precondition failed","retryable":false});
    let mut wrong_result = success.clone();
    wrong_result["result"]["previous_state"] = json!("closed");

    for (name, body) in [
        ("signed_rejection", rejection),
        ("wrong_result_digest", wrong_result),
        ("matching_success", success),
    ] {
        let signed = sign(body, AGENT_A)?;
        let published = &prepared["posts"][name];
        signed_eq(name, &signed, &published["body"]);
        assert_eq!(
            json!(hash(&signed)?),
            published["body_sha256"],
            "{name}.body_sha256"
        );
        assert_eq!(
            json!(hash(&signed["result"])?),
            published["result_sha256"],
            "{name}.result_sha256"
        );
        let envelope: signer::ResultEnvelope = serde_json::from_value(signed)?;
        let validity = signer::Validity {
            not_before: 0,
            not_after: i64::MAX,
        };
        signer::verify_result(&envelope, &key(AGENT_A).verifying_key(), validity, 1)?;
        assert!(matches!(
            signer::verify_result(&envelope, &key(AGENT_B).verifying_key(), validity, 1),
            Err(signer::Error::BadSignature)
        ));
        let mut malformed = envelope;
        malformed.signature = "!".into();
        assert!(matches!(
            signer::verify_result(&malformed, &key(AGENT_A).verifying_key(), validity, 1),
            Err(signer::Error::BadSignature)
        ));
    }
    Ok(())
}

// Run with the dispositions variable unset and again with it set to false.
// The legacy admin-control transport stays enabled in both invocations.
#[tokio::test]
async fn flag_off_preserves_bare_channel_bytes() -> TestResult {
    use super::{control_http, store};
    use axum::{body::to_bytes, http::StatusCode};
    use oteryn_db::test_support;
    use oteryn_internal_api::guard::Identity;
    use sqlx::postgres::PgPoolOptions;
    use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

    assert!(matches!(
        std::env::var("PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED").as_deref(),
        Err(std::env::VarError::NotPresent) | Ok("false")
    ));
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("skipping flag-off PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let _lock = test_support::global_lock_guard().await?;
    let root = oteryn_db::lazy_pool(&url)?;
    let schema = format!("adm_gpo0_{}", Uuid::now_v7().simple());
    test_support::create_fixture_schema(&root, &schema).await?;
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .after_connect({
            let schema = schema.clone();
            move |connection, _| {
                let schema = schema.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path', $1, false)")
                        .bind(schema)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            }
        })
        .connect(&url)
        .await?;

    let outcome: TestResult<_> = async {
        oteryn_db::migrate(&pool).await?;
        let app = control_http::router(
            pool.clone(),
            true,
            vec![control_http::AgentBinding {
                allowed_worlds: vec![],
                allowed_nodes: vec![],
                agent_id: "agent-a".into(),
                identity: Identity::san("urn:test:agent-a")?,
                result_key: Some(control_http::tests::result_key()),
            }],
        )?;
        let post = control_http::tests::post;
        let hello = post(
            app.clone(),
            "hello",
            json!({
                "agent_id":"agent-a", "owner_epoch":10, "build_revision":"fixture",
                "catalog_digest":B64.encode([1; 32]), "worlds":[], "nodes":[],
                "clock":COMPLETED, "operations":[{"operation":"admin.policy.get","version":1}],
            }),
            true,
        )
        .await;

        let issued = OffsetDateTime::now_utc() - Duration::seconds(1);
        let expires = issued + Duration::seconds(60);
        let mut request = fixture!("request");
        request["issued_at"] = json!(issued.format(&Rfc3339)?);
        request["expires_at"] = json!(expires.format(&Rfc3339)?);
        request["actor"]["admin_id"] = json!(uuid(0x24));
        let request = sign(request, 7)?;
        let typed: signer::RequestEnvelope = serde_json::from_value(request.clone())?;
        store::Store::new(pool.clone(), store::Config { enabled: true })
            .enqueue(&store::NewRequest {
                request_id: typed.request_id,
                admin_operation_id: typed.admin_operation_id,
                operation: typed.operation.clone(),
                operation_version: 1,
                kind: store::Kind::Query,
                target: store::Target::default(),
                params: typed.params.0.clone(),
                params_digest: signer::params_digest(&typed.params)?.to_vec(),
                dry_run: false,
                risk_class: store::RiskClass::R0,
                actor: Uuid::parse_str(&typed.actor.admin_id)?,
                reason: json!({"code":"TEST","text":"Conformance vector.","ticket_ref":null}),
                approvals: vec![],
                issued_at: issued,
                expires_at: expires,
                nonce: B64.decode(&typed.nonce)?,
                signer_key_id: typed.signer_key_id.clone(),
                canonical_envelope: signer::adm_x1_signing_bytes(&typed)?,
                signature: B64.decode(&typed.signature)?,
            })
            .await?;

        let poll = json!({"agent_id":"agent-a","owner_epoch":10,"wait_seconds":0,"limit":1});
        let refused = post(app.clone(), "channel", poll.clone(), false).await;
        let mut malformed = poll.clone();
        malformed["limit"] = json!(0);
        let invalid = post(app.clone(), "channel", malformed, true).await;
        let response = post(app.clone(), "channel", poll, true).await;
        let disposition = post(
            app,
            "delivery-dispositions",
            fixture!("wire")["701"]["frame"].clone(),
            true,
        )
        .await;
        Ok((hello, refused, invalid, response, disposition, request))
    }
    .await;

    pool.close().await;
    test_support::drop_fixture_schema(&root, &schema).await?;
    let (hello, refused, invalid, response, disposition, request) = outcome?;
    assert_eq!(hello.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(hello.into_body(), 1024).await?.as_ref(),
        br#"{"status":"registered"}"#
    );
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        to_bytes(refused.into_body(), 1024).await?.as_ref(),
        br#"{"error":{"code":"ADM_FORBIDDEN","retryable":false}}"#
    );
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        to_bytes(invalid.into_body(), 1024).await?.as_ref(),
        br#"{"error":{"code":"ADM_INVALID_PARAMS","retryable":false}}"#
    );
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(response.into_body(), 4096).await?.as_ref(),
        bytes(&json!([request]))?
    );
    assert_eq!(disposition.status(), StatusCode::NOT_FOUND);
    assert_eq!(disposition.headers()["content-type"], "application/json");
    assert_eq!(
        to_bytes(disposition.into_body(), 1024).await?.as_ref(),
        br#"{"error":{"code":"ADM_CONTROL_MISSING","retryable":false}}"#
    );
    Ok(())
}
