import { expect } from '@playwright/test';
import { pool } from '../helpers.mjs';

// The runner stops the worker, because its writes would change the tables that the refusal
// checks compare. Email changes need its presence, so this session holds the same shared
// lock for the time of `run` (crates/identity/src/email_change_readiness.rs, Role::Worker).
export async function withEmailChangeWorker(run) {
  const db = pool();
  const client = await db.connect();
  try {
    const { rows: [{ locked }] } = await client.query(
      "SELECT pg_try_advisory_lock_shared(hashtextextended(current_schema() || '/' || $1, 0)) AS locked",
      [`oteryn.email-change/worker/${process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443'}`]);
    expect(locked, 'email change worker presence').toBe(true);
    return await run();
  } finally {
    client.release(true);
    await db.end();
  }
}
