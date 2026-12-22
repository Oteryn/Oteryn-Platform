import { randomUUID } from 'node:crypto';
import { expect, test } from '@playwright/test';
import { query } from '../staff-rbac-helpers.mjs';
import { csrfPage } from './actors.mjs';
import { withEmailChangeWorker } from './email-change-worker.mjs';

export const recoveryMethods = [
  ['POST', '', 200], ['POST', '/confirm', 200],
  ['POST', '/revoke', 302], ['DELETE', '', 303],
];
export const emailChangeRoutes = ['', '/pl', '/en'].map(prefix => ['POST', `${prefix}/account/security/email`]);

export async function exerciseRecovery(actor, prefix, locale, snapshot, verifyRefusal, openIndependentActor) {
  const { account } = actor;
  const origin = process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443';
  const path = `${prefix}/account/recovery-key`;
  actor.key = 'OTERYN-00000000-00000000-00000000-00000000-00000000';

  async function recover(method, suffix, status, subject = actor) {
    const { request, token, account, accountId } = subject;
    return test.step(`${method} ${path}${suffix}`, async () => {
      const before = account ? null : await snapshot();
      const credentials = { current_password: account?.password ?? 'unused' };
      const send = form => request.fetch(`${path}${suffix}`, {
        method, form: { ...credentials, ...form }, headers: { origin, 'x-csrf-token': token }, maxRedirects: 0,
      });
      const stored = async () => (await query(`
        SELECT confirmed_at IS NOT NULL AS confirmed, revoked_at IS NOT NULL AS revoked
        FROM account_recovery_keys WHERE account_id=$1
      `, [accountId]))[0];
      if (account && suffix === '/revoke') {
        // The password alone does not revoke a confirmed key: crates/identity/src/step_up.rs:114.
        const refused = await send({});
        try {
          expect(refused.status()).toBe(302);
          expect(await stored(), 'a confirmed key needs a step-up proof').toEqual({ confirmed: true, revoked: false });
        } finally {
          await refused.dispose();
        }
      }
      const response = await send(suffix === '/confirm' ? { recovery_key: subject.key }
        : suffix === '/revoke' ? { step_up: subject.key } : {});
      try {
        expect(response.status(), 'crates/identity/src/recovery_key_http.rs:230').toBe(account ? status : 403);
        if (before) await verifyRefusal(before);
        if (account && method === 'POST' && !suffix) {
          const match = /<p class="op-code">(OTERYN(?:-[0-9A-F]{8}){5})<\/p>/.exec(await response.text());
          expect(Boolean(match), 'one-time recovery key rendered').toBe(true);
          subject.key = match[1];
        } else if (account) {
          const { confirmed, revoked } = await stored();
          if (suffix === '/confirm') expect(confirmed, 'recovery key confirmed').toBe(true);
          else {
            expect(response.headers().location).toMatch(/^\/(pl|en)\/account\/recovery-key$/);
            expect(revoked, 'recovery key revoked').toBe(true);
          }
        }
      } finally {
        await response.dispose();
      }
    });
  }

  // A change proved by the recovery key ends every browser session of its account.
  async function changeEmail({ request, token, account, accountId, key } = actor) {
    const change = `${prefix}/account/security/email`;
    const email = `matrix-change-${randomUUID()}@example.invalid`;
    await test.step(`POST ${change}`, async () => {
      const before = account ? null : await snapshot();
      const response = await withEmailChangeWorker(() => request.post(change, {
        form: {
          current_password: account?.password ?? 'unused', email, email_confirmation: email, proof: key, recovery: 'true',
        },
        headers: { origin, 'x-csrf-token': token }, maxRedirects: 0,
      }));
      try {
        expect(response.status(), 'crates/identity/src/email_change_http.rs:314').toBe(302);
        const destination = account ? /^\/(pl|en)\/email-change\/recover$/ : /^\/(pl|en)\/login$/;
        expect(response.headers().location).toMatch(destination);
        if (before) await verifyRefusal(before);
        else {
          const [row] = await query(`
            SELECT immediate FROM account_email_changes WHERE account_id=$1 AND new_email=$2
          `, [accountId, email]);
          expect(row?.immediate, 'current recovery proof created the pending change').toBe(true);
          expect(await query('SELECT 1 FROM web_sessions WHERE account_id=$1', [accountId]),
            'the recovery proof signed the account out').toHaveLength(0);
        }
      } finally {
        await response.dispose();
      }
    });
  }

  async function withIndependentActor(run) {
    const independent = await openIndependentActor();
    try {
      independent.token = await csrfPage(independent.request, `/${locale}/`);
      await run(independent);
    } finally {
      await independent.request.dispose();
    }
  }

  for (const [method, suffix, status] of recoveryMethods) {
    if (account && method === 'DELETE') {
      // The account's five hourly management calls are shared across method aliases.
      await withIndependentActor(async independent => {
        await recover('POST', '', 200, independent);
        await recover(method, suffix, status, independent);
      });
      continue;
    }
    await recover(method, suffix, status);
    if (suffix !== '/confirm') continue;
    if (!account) await changeEmail();
    else {
      await withIndependentActor(async independent => {
        await recover('POST', '', 200, independent);
        await recover('POST', '/confirm', 200, independent);
        await changeEmail(independent);
      });
    }
  }
}
