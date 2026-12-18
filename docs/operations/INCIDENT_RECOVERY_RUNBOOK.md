# Oteryn Platform incident and recovery runbook

Use this runbook for the live Rust Portal on `oteryn-vps`. The deployment
layout and encrypted backup procedure are in the [Oracle operator guide](../../deploy/oracle/README.md).
Run host commands from the authorized operator console. Keep raw logs, private
configuration, dumps, account data and witness files in restricted custody.
Put only redacted findings and references in the incident record.

## Declare, page and hand over

Treat suspected credential or MFA compromise, unauthorized role changes,
database corruption, a failed release with unknown schema state, and loss of
origin control as urgent. The first responder owns the incident until an
authorized incident lead explicitly accepts it.

- Page the Platform on-call (incident coordination), Oracle deployment owner
  (runner, host, edge and release journal), and database/backup owner (write
  fence, backup identity and restore). Page the security owner for compromised
  accounts, role changes or credentials, the mail/DNS owner for sender or
  domain incidents, and the Game integration owner for native auth, evidence
  or cross-system state. The release owner authorizes reopening.
- Use the owner-approved duty roster retained off-host, with the primary and
  alternate phone or pager and an independent incident channel. Keep that copy
  available without the VPS, Portal, its SMTP provider or its DNS. If the
  primary fails to acknowledge within the roster deadline, call the alternate
  and then the release owner. An unavailable roster, unacknowledged page or
  missing authorization keeps affected capabilities fenced.
- Send the incident ID, UTC time and impact, environment, candidate and
  last-known-good SHAs, representative `X-Request-ID` values, containment so
  far, decisions needed and next update time. Record the receiving owner's
  acknowledgement and the exact authority transferred (for example, staging
  only, or production read-only). The incoming lead confirms the active
  fences and who can lift them. Record delivery and acknowledgement separately.
- Publish a redacted EN/PL update through `/admin/status` when the Portal and
  DB are reachable and an authorized staff member is available. During a
  Portal or DB outage use the owner-approved off-host channel and record the
  timestamp and link in the incident record. Treat the Portal's public status
  pages and Atom feeds as part of the Portal failure domain.

## Read status and isolate

The live Compose project is `oteryn-portal`, using
`/opt/oteryn-portal/compose.yml`. Its roles are `portal` (HTTP and internal
issuer), `portal-worker` (outbox and scheduled work), `portal-gateway` (native
gateway), and `portal-pg` (PostgreSQL). The separate `portal migrate` one-off
uses the schema owner. The manual Oracle qualification composition is a
different layout.

```bash
portal_compose() {
  docker compose -p oteryn-portal -f /opt/oteryn-portal/compose.yml "$@"
}
portal_compose ps --all portal portal-worker portal-gateway portal-pg
sudo env SSH_ORIGINAL_COMMAND=status /usr/bin/python3 /opt/oteryn-oracle/actions-deploy.py platform
```

The same status action is available in `Oracle Operations` on `main` with
`action=status` and no source SHA. Success prints `platform_ready=true` after
all four containers pass status, the three application roles share the
recorded revision, and direct `/readyz`, `/en/register` and `/pl/register`
return HTTP 200. A pending journal or missing current receipt refuses this
check. Keep that refusal in the incident record even if the public site loads.

From the host, use the private bridge to separate application and edge
failures. Require each expected HTTP status without following redirects.

```bash
portal_ip=$(docker inspect --format '{{(index .NetworkSettings.Networks "oteryn-oracle_private").IPAddress}}' oteryn-portal-portal-1)
test -n "$portal_ip"
for path in /healthz /readyz /en/register /pl/register; do
  printf '%s ' "$path"
  curl --noproxy '*' --silent --show-error --max-time 10 --output /dev/null \
    --write-out '%{http_code}\n' "http://$portal_ip:8080$path"
done
```

`/healthz` tests the process. `/readyz` returns 503 on a failed DB probe. From
off-host, check HTTPS on `oteryn.com` and the affected configured host. If native
gateway service is already authorized, check its `/ready` and `/version` on
`gateway.oteryn.com`. A ready gateway does not qualify native login.

Pause runner dispatch and obtain the Oracle owner's confirmation that any
in-flight deploy or migration has stopped or reached a known state before
changing Compose. With incident-lead approval, have the edge owner block
affected ingress through the configured controls. For an unsafe writer or
suspect DB, stop all three app roles and confirm they are no longer running.

```bash
portal_compose stop portal portal-worker portal-gateway
portal_compose ps --all portal portal-worker portal-gateway portal-pg
```

The DB owner must also fence other writers, including one-off migration or
operator clients. Retain the DB, journals, backups and witness. Leave real
payments off (`OTERYN_PAYMENTS_ENABLED`, `OTERYN_STRIPE_ENABLED` and
`PORTAL_PAYMENTS_PROVIDER_WEBHOOK_ENABLED` disabled). Game incident checks use
only capabilities already authorized and enabled under their existing flags.
Leave those flags at their default off in drills.

For suspected account compromise, use supported identity recovery and session
revocation with security-owner approval. Review `account_roles` and the
append-only `audit_log`, using the audited staff role-management path for
changes and preserving a legitimate platform administrator. Require MFA and
permission checks with approved authorized and unauthorized accounts before
reopening staff routes. Browser session revocation alone cannot establish
native session revocation. Coordinate enabled native capabilities with the
Game integration owner through the applicable contract.

## Reconcile a failed release journal

1. On `oteryn-vps`, inspect the retained records under
   `/opt/oteryn-oracle/state/actions`. Record candidate SHA, phase, schema and
   image IDs from `platform-pending.json`, and the previously accepted SHA
   from `platform-current.json` and its `<sha>-platform.json` receipt. Review
   the private `failure-*.log` for the actual failure. Compare the retained
   `<candidate>-portal.compose.before` and `<candidate>-portal.gateway.before`
   with the active files in private. Inspect each running app image and its
   `org.opencontainers.image.revision` label. The helper can restart the
   previous images after migration or readiness failure while leaving the
   pending marker and database in place.

   ```bash
   actions_state=/opt/oteryn-oracle/state/actions
   jq '{sha, phase, schema, previous_image, platform_image}' \
     "$actions_state/platform-pending.json" "$actions_state/platform-current.json"
   for role in portal portal-worker portal-gateway; do
     docker inspect --format '{{.Name}} {{.Image}} {{.State.Status}} {{.RestartCount}}' "oteryn-portal-$role-1"
   done
   docker image inspect --format '{{index .Config.Labels "org.opencontainers.image.revision"}}' \
     "$(docker inspect --format '{{.Image}}' oteryn-portal-portal-1)"
   ```

   Compare the gateway and worker image IDs with the portal's before relying
   on its label. A missing current record on a first release leaves no
   runner-qualified predecessor.
2. Treat `prepared` as incomplete release evidence, `schema_unknown` as
   ambiguous migration outcome, `schema_known` as migration exit success
   requiring independent schema and readiness verification, and a retained
   `ready` as an interrupted finalization until verified against the running
   roles and both receipts. Inspect the live migration ledger as described
   below. Compare the applied versions and checksums with the qualified
   source inventories of both revisions. A missing ledger, failed migration,
   unexpected row, or unreadable schema keeps the writers fenced. An app
   image rollback says nothing about the schema.
3. The Oracle and DB owners choose the recovery direction. Use the predecessor
   only if the actual schema is compatible. Otherwise require a qualified
   forward fix or a separately authorized restore. Retain the pending record,
   pre-release dump, and both file snapshots. There is no automatic migration
   reversal or journal-clear command. Any host-side retirement of a pending
   marker requires an approved reconciliation record with the identified
   schema, running image, receipt consistency, preserved original journal and
   evidence that no runner is active. An unknown outcome remains pending.
4. After the authorized reconciliation, run ordinary `platform status` again,
   verify the expected revision, take two consecutive passing readiness
   samples with unchanged app restart counts, and repeat the affected login,
   registration, mail and staff checks. Dispatch a subsequent deploy only via
   `Oracle Operations` for qualified protected main. Never fabricate a
   current receipt to make status pass.

## PostgreSQL and retained witness recovery

1. With writers fenced, have the DB owner identify the live Compose DB,
   PostgreSQL major version, system identifier, desired UTC recovery point and
   intended PostgreSQL timeline before selecting backup artifacts. Use the Oracle
   [R2 procedure](../../deploy/oracle/README.md#recovery-from-r2) to verify that
   every manifest WAL range fits the intended timeline's lineage. If the latest
   base before the target is incompatible, check older candidates until a
   compatible base is found. Verify contiguous WAL and the required history,
   and set `recovery_target_timeline` to the checked timeline. Confirm the
   Platform spool actually belongs to `portal-pg`. A successful drill must cover
   the live DB's cluster. The release's `<sha>-platform.dump` is a separate
   logical backup.
   List it with `pg_restore --list` and fully restore it into a disposable DB
   before considering it as an alternative. It has no WAL coverage.
2. Recover PostgreSQL 18.6 into a new network-isolated instance and volume
   with no application, worker, gateway, or Game clients attached. Verify the
   encrypted and plaintext checksums, run `pg_verifybackup` on the physical
   base before starting the restore, and require recovery to reach and
   promote at the intended target. Preserve the original live volume. The
   Oracle weekly job runs through `oteryn-restore-test.service`; assess
   `/opt/oteryn-oracle/state/offsite/restore-test.json` for `ok`, timestamps,
   target, migration version, row counts and replayed remote WAL for the
   right cluster. A failed or stale drill is escalation evidence.
3. Inspect the migration ledger, accounts and RBAC counts against the expected
   snapshot, and verify recent audit, CMS and provisioning state using
   restricted access. Use this host-console query for journal diagnosis on
   the live DB and the same SQL against the isolated restore using its own
   separately verified connection.

   ```bash
   docker exec -i oteryn-portal-portal-pg-1 sh -c \
     'exec psql -X -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "${POSTGRES_DB:-$POSTGRES_USER}"' <<'SQL'
   BEGIN READ ONLY;
   SELECT current_database(), current_setting('server_version'), system_identifier
     FROM pg_control_system();
   SELECT version, success, encode(checksum, 'hex') AS checksum
     FROM _sqlx_migrations ORDER BY version;
   SELECT count(*) AS accounts FROM accounts;
   SELECT count(*) AS assigned_roles FROM account_roles;
   SELECT max(created_at) AS latest_audit_at FROM audit_log;
   COMMIT;
   SQL
   ```

4. For an already enabled native evidence deployment, verify the actual
   portal mount and custody off the DB volume. The documented Oracle path is
   `/opt/oteryn-oracle/native-evidence-witness`, mounted at
   `/var/lib/oteryn/witness` and referenced by
   `GAME_AUTH_NATIVE_EVIDENCE_HIGH_WATER_DIRECTORY`. Preserve the existing
   `witness-store.id` and all floors together, with their ownership and modes.
   Compare the restored `native_evidence_witness_stores.store_id` at `id=1`
   privately with the retained marker. A different marker, missing witness or
   unproven provenance blocks reopening. A pre-binding restore can rebind a
   proven retained store through the normal evidence path. Rust reconciles
   committed forward state via that path under locks. A restored source
   below a retained floor must remain unavailable. Select a qualified restore
   point at or above the floor, or escalate for reviewed fix-forward. Never
   lower, empty or recreate a witness to make a restore pass. Keep signing
   custody and any approved witness backup outside the DB backup spool.
5. With the Game integration owner, confirm allowed evidence observations and
   expected fail-closed replies on the configured internal mTLS surface with
   a scoped test identity before allowing native traffic. A Platform PITR can
   lose both a command intent and its idempotency record while Game keeps the
   decision. Keep affected commands fenced until reconciled by both owners
   under the [cross-system restore contract](../contracts/OTERYN_V2_GAME_RESTORE_RECONCILIATION_CONTRACT.md#platform-restore-the-other-direction).
   Review pending and dead outbox work against external effects before
   starting the worker. Record actual RTO, recovery point and measured data
   loss (RPO), including any unknowns. Only the DB and incident owners can
   authorize cutover to the verified new volume, followed by readiness,
   scoped flows, a fresh backup and recorded release-owner approval.

## SMTP and sender-domain verification

Compare the effective `portal` and `portal-worker` settings privately for
`OTERYN_SMTP_HOST`, `OTERYN_SMTP_USERNAME`, `OTERYN_SMTP_PASSWORD`,
`OTERYN_MAIL_FROM`, `OTERYN_SMTP_TLS_MODE`, `OTERYN_SMTP_PORT` and
`OTERYN_PUBLIC_ORIGIN`. Alerts can override the sender via `OTERYN_SMTP_FROM`.
Use edge HTTPS for user links. Partial or invalid registration mail settings
can refuse worker startup and registration POSTs return 503 when delivery is
disabled. Keep verification jobs queued until the approved configuration is
restored.

From an approved network path, substitute the configured SMTP host and port.
Use STARTTLS (default port 587) or implicit TLS (default port 465), as configured.

```bash
openssl s_client -starttls smtp -connect "${smtp_host}:${smtp_port}" \
  -servername "$smtp_host" -verify_hostname "$smtp_host" -verify_return_error </dev/null
# For implicit TLS, omit the two arguments: -starttls smtp
dig +short TXT "$envelope_sender_domain"
dig +short TXT "${dkim_selector}._domainkey.${dkim_domain}"
dig +short TXT "_dmarc.${from_domain}"
```

Resolve SPF at the envelope sender domain, DKIM at the provider's selector
and signing domain, and DMARC at the visible From domain (check its
organizational domain if it has no policy of its own). Compare DNS with the
mail owner's approved provider settings. The TLS check does not establish
SMTP authentication or delivery. Use a controlled mailbox and approved test
account to submit registration and, where enabled, password recovery through
the actual Portal and worker. Verify provider acceptance and receipt,
Authentication-Results (SPF, DKIM and DMARC alignment), and the HTTPS link
origin and expected account flow. No plaintext fallback, bypass, or bulk
outbox replay. Report the time, message reference, redacted results and delivery
lag to the mail owner.

## Alert and telemetry triage

- Compare off-host HTTPS and on-host readiness. If the app is healthy
  directly but unreachable off-host, escalate to the edge/DNS owner.
  Check `portal_compose logs --since 15m --tail 200 portal portal-worker portal-gateway portal-pg`
  privately and correlate request IDs, releases and restart counts.
- Use the approved collector for bearer-protected `/metrics`
  (`OTERYN_METRICS_TOKEN`). Treat absence, 429 and `portal_metrics_db_up 0`
  separately. For a 5xx spike, inspect the redacted error group and trend.
  Check `portal_worker_jobs`, `portal_outbox_oldest_age_seconds` and mail
  backlog to distinguish a consumer failure from a Portal read outage.
  Operations email uses `OTERYN_ALERT_EMAILS`, `OTERYN_ALERT_5XX_THRESHOLD`
  and the worker mail outbox. Confirm off-host alert receipt independently
  when DB, worker or SMTP is suspected.
- For backup alarms run `systemctl status oteryn-offsite-backup.service oteryn-restore-test.service`
  and `journalctl -u oteryn-offsite-backup.service -u oteryn-restore-test.service --since today`
  privately. Check `ok` and freshness of both offsite JSON records even if a
  unit is no longer failed. Report stalled WAL, checksum failure or absent
  receipts to the DB/backup owner and keep restore approval pending.

Close with UTC timeline, exact affected/recovery SHAs, service and dependency
checks, off-host acknowledgement, and explicit sign-off by the incident lead
and relevant owners. A passed local drill qualifies its fixtures only.

## Drill record (2026-11-29 UTC)

Local tabletop and fixture drills on base
`24f6eb6d2ca4d703757e0a7db14f255e3bac0228`. No live traffic, provider credentials,
paid operations or Game traffic were used.

| Exercise | Injected condition and decision |
|---|---|
| Handover tabletop | Candidate failed during migration and Portal SMTP was unavailable. Walked the off-host paging path with simulated Platform, Oracle and DB owners. With a simulated DB-owner acknowledgement, delegated read-only diagnosis and retained the write fence. With acknowledgement missing, escalated to the alternate and withheld recovery authority. Both scenarios kept the Portal status and mail channels out of the handover dependency chain. |
| Failed-release drill | The Oracle helper tests injected migration and readiness failures. The predecessor Compose and gateway files returned, and the pending journal retained `schema_unknown` or `schema_known` respectively. The migration failure refused normal status. The qualified success path and malformed deploy commands exercised the same helper. |
| Restore drill | The Oracle restore suite replayed archived WAL into real, isolated PostgreSQL 18.6 databases and checked the target, row counts and migration version. Corrupt ciphertext and missing WAL failed the drill. The ledger query ran separately against a disposable PostgreSQL 18.6 fixture. |
| Witness drill | PostgreSQL-backed Rust evidence tests exercised successful forward reconciliation, a replaced store, a database below its floor and malformed requests. The fixture left the floor intact and the affected reads unavailable on a rollback. |
| Mail and alert tabletop | An off-host probe failed while direct readiness passed, so the edge/DNS owner took the reachability check. SMTP was also unavailable, so the incident lead used the off-host route, left recovery mail queued and withheld mail clearance pending TLS, DNS alignment and delivery evidence. |

Reproduce the local suite from the repository root with Docker available
(`test_restore_test.py` uses the pinned PostgreSQL image and a stand-in R2
transport). Use disposable PostgreSQL 18.6 with
`max_locks_per_transaction=256` for the Rust evidence tests.

```bash
python3 -B -m unittest discover -s deploy/oracle -p 'test_actions_deploy.py'
python3 -B -m unittest discover -s deploy/oracle -p 'test_offsite_backup.py'
python3 -B -m unittest discover -s deploy/oracle -p 'test_restore_test.py'
(cd portal-rs && : "${PORTAL_TEST_DATABASE_URL:?set a disposable PostgreSQL URL}" &&
  cargo test --locked -p oteryn-gameauth --lib evidence::tests:: -- --nocapture --test-threads=2)
```

Release sign-off still requires the owners to verify the off-host roster,
receive and acknowledge an actual test page, rehearse with the approved
deployment, and record the live cluster's backup identity and measured RTO
and RPO. The mail/DNS owner records received-message authentication and
delivery results using approved accounts.
