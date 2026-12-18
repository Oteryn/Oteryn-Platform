use super::*;

fn words(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

#[test]
fn parses_dry_run_and_actor_and_refuses_a_missing_actor() {
    let actor = Uuid::now_v7();
    let id = actor.to_string();
    assert_eq!(
        parse_args(&words(&["--dry-run", "--actor", &id])),
        Ok(Command {
            dry_run: true,
            actor
        })
    );
    assert_eq!(
        parse_args(&words(&["--actor", &id])),
        Ok(Command {
            dry_run: false,
            actor
        })
    );
    assert_eq!(parse_args(&words(&["--dry-run"])), Err(USAGE));
    assert_eq!(parse_args(&words(&[])), Err(USAGE));
    assert_eq!(parse_args(&words(&["--actor"])), Err(USAGE));
    assert_eq!(
        parse_args(&words(&["--actor", &id, "--actor", &id])),
        Err(USAGE)
    );
    assert_eq!(
        parse_args(&words(&["--dry-run", "--dry-run", "--actor", &id])),
        Err(USAGE)
    );
    assert_eq!(parse_args(&words(&["--actor", "staff"])), Err("Denied"));
    assert_eq!(
        parse_args(&words(&["--actor", &Uuid::nil().to_string()])),
        Err("Denied")
    );
    let refund = DeadRefund {
        operation: actor,
        job: actor,
        state: "pending".into(),
        attempt: None,
    };
    assert_eq!(
        line(&refund, true),
        format!("operation={id} job={id} state=pending attempt=- action=would_revive")
    );
}

#[test]
fn confirm_unpaid_requires_an_explicit_job_actor_and_evidence() {
    let actor = Uuid::now_v7();
    let job = Uuid::now_v7();
    let mut args = words(&[
        "--actor",
        &actor.to_string(),
        "--job",
        &job.to_string(),
        "--evidence",
        "case-fixture",
    ]);
    assert_eq!(
        parse_confirmation(&args),
        Ok(ConfirmUnpaid {
            actor,
            job,
            evidence: "case-fixture"
        })
    );
    args[5] = "case <bad>".into();
    assert_eq!(parse_confirmation(&args), Err("Invalid"));
    args.truncate(4);
    assert_eq!(parse_confirmation(&args), Err(CONFIRM_USAGE));
    assert_eq!(parse_args(&args), Err(USAGE));
}

#[tokio::test]
async fn confirm_unpaid_with_flags_off_is_disabled_before_accessing_database()
-> Result<(), sqlx::Error> {
    let pool = sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    for enabled in ["OTERYN_PAYMENTS_ENABLED", "OTERYN_REFUNDS_ENABLED"] {
        let result = confirm_unpaid(
            &pool,
            ConfirmUnpaid {
                actor: Uuid::now_v7(),
                job: Uuid::now_v7(),
                evidence: "case-fixture",
            },
            |key| (key == enabled).then(|| "true".into()),
        )
        .await;
        assert_eq!(result, Err("Disabled"));
    }
    Ok(())
}
