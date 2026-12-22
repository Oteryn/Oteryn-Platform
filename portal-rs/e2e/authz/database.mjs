import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { expect } from '@playwright/test';
import pg from 'pg';
import { pool } from '../helpers.mjs';

const identifier = value => '"' + value.replaceAll('"', '""') + '"';

export function privateEnvironment(reportPath, report) {
  const environment = JSON.parse(readFileSync(join(dirname(reportPath), 'secrets/env.json'), 'utf8'));
  const url = new URL(environment.OTERYN_DATABASE_URL);
  if (environment.OTERYN_ENV !== 'testing' || !['localhost', '127.0.0.1', '[::1]'].includes(url.hostname)
      || !report.database.startsWith('portal_e2e_') || url.pathname !== `/${report.database}`) {
    throw new Error('Private listener effects can only be checked on the disposable harness database');
  }
  return environment;
}

export function privateDatabase(reportPath, report) {
  const { OTERYN_DATABASE_URL } = privateEnvironment(reportPath, report);
  return database(new pg.Pool({ connectionString: OTERYN_DATABASE_URL, max: 1 }));
}

export function database(db = pool()) {
  async function snapshot(sessionHash, rateCharge, trackOAuth = false) {
    const client = await db.connect();
    try {
      await client.query('BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY');
      const { rows: tables } = await client.query(`
        SELECT n.nspname AS schema, c.relname AS name
        FROM pg_class c
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE c.relkind = 'r' AND n.nspname !~ '^pg_' AND n.nspname <> 'information_schema'
        ORDER BY n.nspname, c.relname
      `);
      const { rows: [session] } = sessionHash ? await client.query(`
        SELECT account_id, (extract(epoch FROM last_seen_at) * 1000000)::bigint AS last_seen
        FROM public.web_sessions WHERE id_hash = $1
      `, [sessionHash]) : { rows: [] };
      const { rows: [activity] } = session?.account_id ? await client.query(`
        SELECT (extract(epoch FROM last_activity) * 1000000)::bigint AS last_activity,
               (extract(epoch FROM updated_at) * 1000000)::bigint AS updated_at,
               encode(sha256(convert_to((to_jsonb(t) - ARRAY['last_activity', 'updated_at'])::text, 'UTF8')), 'hex') AS stable
        FROM public.referral_activity t WHERE account_id = $1
      `, [session.account_id]) : { rows: [] };
      const nativeBudget = rateCharge?.table === 'native_admission_budgets';
      const { rows: rates } = nativeBudget ? await client.query(`
        SELECT encode(credential_hash,'hex') AS key, extract(epoch FROM window_start)::text AS window,
               requests::int AS count FROM public.native_admission_budgets
      `) : rateCharge ? await client.query(`
        SELECT limiter_name,encode(key_hash,'hex') AS key,window_start::text AS window,count::int
        FROM public.web_rate_limits
      `) : { rows: [] };
      const nonAuditTables = tables.filter(({ schema, name }) => schema !== 'public'
        || (name !== 'audit_log'
          && (!rateCharge || name !== (nativeBudget ? 'native_admission_budgets' : 'web_rate_limits'))
          && (!trackOAuth || name !== 'oauth_security_events')));
      const values = [];
      const parameter = value => '$' + values.push(value);
      const statements = nonAuditTables.map(({ schema, name }) => {
        const relation = `${identifier(schema)}.${identifier(name)}`;
        const table = parameter(relation);
        const ownReferral = schema === 'public' && name === 'referral_activity' && session?.account_id;
        const ownSession = schema === 'public' && name === 'web_sessions' && sessionHash;
        const rowData = ownSession ? `CASE WHEN id_hash = ${parameter(sessionHash)} THEN
          to_jsonb(t) - ARRAY['last_seen_at', 'updated_at', 'idle_expires_at']
          ELSE to_jsonb(t) END` : 'to_jsonb(t)';
        return `
          (${table}::text, (
            SELECT encode(sha256(convert_to(COALESCE(string_agg(digest, '' ORDER BY digest), ''), 'UTF8')), 'hex')
            FROM (
              SELECT encode(sha256(convert_to((${rowData})::text, 'UTF8')), 'hex') AS digest
              FROM ONLY ${relation} t
              ${ownReferral ? `WHERE account_id <> ${parameter(session.account_id)}` : ''}
            ) rows
          ))
        `;
      });
      const { rows: fingerprints } = await client.query(`
        SELECT relation, digest FROM (VALUES ${statements.join(',')}) AS fingerprints(relation, digest)
      `, values);
      const state = new Map(fingerprints.map(({ relation, digest }) => [relation, digest]));
      const { rows: auditRows } = await client.query(`
        SELECT id::text, action, encode(sha256(convert_to(to_jsonb(t)::text, 'UTF8')), 'hex') AS digest
        FROM public.audit_log t
      `);
      const audit = new Map(auditRows.map(({ id, action, digest }) => [id, { action, digest }]));
      const { rows: oauthEvents } = trackOAuth ? await client.query(`
        SELECT id, event, account_id, encode(sha256(convert_to(to_jsonb(t)::text, 'UTF8')), 'hex') AS digest
        FROM public.oauth_security_events t
      `) : { rows: [] };
      const { rows: [{ errors, evidence }] } = await client.query(`
        SELECT (SELECT COALESCE(sum(occurrence_count),0)::int FROM public.portal_errors) AS errors,
               (SELECT count(*)::int FROM public.audit_evidence_records) AS evidence`);
      await client.query('COMMIT');
      return { state, audit, session, activity, rates, rateCharge, oauthEvents, errors, evidence };
    } catch (error) {
      await client.query('ROLLBACK');
      throw error;
    } finally {
      client.release();
    }
  }

  return { snapshot, query: async (sql, bindings) => (await db.query(sql, bindings)).rows, close: () => db.end() };
}

export function rateKey(...parts) {
  const hash = createHash('sha256');
  for (const part of parts) {
    const length = Buffer.alloc(8);
    length.writeBigUInt64BE(BigInt(Buffer.byteLength(part)));
    hash.update(length).update(part);
  }
  return hash.digest('hex');
}

function assertRateCharge(before, after) {
  expect(after.rateCharge).toEqual(before.rateCharge);
  if (before.rateCharge.table === 'native_admission_budgets') {
    const { key } = before.rateCharge;
    const other = rows => rows.filter(row => row.key !== key).sort((a, b) => a.key.localeCompare(b.key));
    expect(other(after.rates), 'other native admission budgets').toEqual(other(before.rates));
    const previous = before.rates.find(row => row.key === key);
    const current = after.rates.find(row => row.key === key);
    expect(Boolean(current), 'native gateway bucket charged').toBe(true);
    if (previous && previous.window === current.window) {
      expect(current.count).toBe(previous.count + 1);
    } else {
      expect(current.count).toBe(1);
      if (previous) expect(Number(current.window)).toBeGreaterThanOrEqual(Number(previous.window) + 60);
    }
    return;
  }
  const index = rows => new Map(rows.map(({ limiter_name, key, window, count }) =>
    [JSON.stringify([limiter_name, key, window]), count]));
  const original = index(before.rates);
  const current = index(after.rates);
  const changed = [...new Set([...original.keys(), ...current.keys()])]
    .filter(key => current.get(key) !== original.get(key));
  expect(changed.length, 'exactly one rate-limit bucket changed').toBe(1);
  const [policy, key] = JSON.parse(changed[0]);
  expect(policy).toBe(before.rateCharge.policy);
  expect(key === before.rateCharge.key, 'charged bucket belongs to the expected actor').toBe(true);
  expect(current.get(changed[0])).toBe((original.get(changed[0]) ?? 0) + 1);
}

// The portal records each 5xx answer before it sends it, so a refusal with a server error
// (`serverErrors` = 1) adds exactly one occurrence.
export function assertRefusalState(before, after, denialActions = [], oauthDenials = [], serverErrors = 0) {
  if (before.rateCharge || after.rateCharge) assertRateCharge(before, after);
  if (JSON.stringify(before.activity) !== JSON.stringify(after.activity)) {
    expect(Boolean(after.activity && after.session && before.session), 'referral write has a tracked session')
      .toBe(true);
    const lastSeen = BigInt(after.session.last_seen);
    const previousActivity = BigInt(before.activity?.last_activity ?? '0');
    expect(lastSeen > BigInt(before.session.last_seen), 'session activity advanced').toBe(true);
    expect(after.activity.last_activity, 'referral activity follows the session refresh')
      .toBe(String(lastSeen > previousActivity ? lastSeen : previousActivity));
    expect(BigInt(after.activity.updated_at) >= lastSeen, 'referral update follows session activity').toBe(true);
    if (before.activity) {
      expect(after.activity.stable, 'referral row identity and other fields are unchanged').toBe(before.activity.stable);
    }
  }
  const relations = new Set([...before.state.keys(), ...after.state.keys()]);
  const changed = [...relations].filter(table => before.state.get(table) !== after.state.get(table)).sort();

  const changedAudit = [...before.audit].filter(([id, row]) => row.digest !== after.audit.get(id)?.digest);

  const addedActions = [...after.audit]
    .filter(([id]) => !before.audit.has(id))
    .map(([, row]) => row.action)
    .sort();
  expect({
    changedNonAuditTables: changed,
    changedOrRemovedAuditRows: changedAudit.length,
    addedAuditActions: addedActions,
  }, 'refusal database effects').toEqual({
    // A trigger adds one evidence record for each audit row, in the same statement.
    changedNonAuditTables: [
      ...(denialActions.length ? ['"public"."audit_evidence_records"'] : []),
      ...(serverErrors ? ['"public"."portal_error_rate"', '"public"."portal_errors"'] : []),
    ],
    changedOrRemovedAuditRows: 0,
    addedAuditActions: [...denialActions].sort(),
  });
  expect(after.errors - before.errors, 'recorded server errors').toBe(serverErrors);
  expect(after.evidence - before.evidence, 'recorded audit evidence').toBe(denialActions.length);
  const previousEvents = new Map(before.oauthEvents.map(row => [row.id, row.digest]));
  const currentEvents = new Map(after.oauthEvents.map(row => [row.id, row.digest]));
  expect([...previousEvents].filter(([id, digest]) => currentEvents.get(id) !== digest)).toHaveLength(0);
  const added = after.oauthEvents.filter(row => !previousEvents.has(row.id))
    .map(({ event, account_id }) => [event, account_id]);
  expect(added.sort(), 'OAuth refusal events').toEqual([...oauthDenials].sort());
}
