import { Socket } from 'node:net';
import pg from 'pg';

export async function withAdminConnection(url, operation) {
  const socket = new Socket();
  const admin = new pg.Client({
    connectionString: url.href,
    stream: socket,
    connectionTimeoutMillis: 3_000,
    statement_timeout: 5_000,
    query_timeout: 6_500,
  });
  // In-flight queries reject through their promises. Handle idle disconnects too.
  admin.on('error', () => {});
  try {
    await admin.connect();
    return await operation(admin);
  } finally {
    const ended = admin.end();
    socket.destroy();
    await ended;
  }
}

export function lockDatabaseName(admin, name) {
  return admin.query('SELECT pg_advisory_lock(hashtextextended($1, 0))', [name]);
}

export async function allocateDisposableDatabase(adminURL, name) {
  if (!/^portal_e2e_[a-z0-9_]+$/.test(name) || name.length > 63) {
    throw new Error('Invalid disposable database name');
  }
  const release = () => withAdminConnection(adminURL, async admin => {
    // A disconnected creator can still be finishing its statement.
    await lockDatabaseName(admin, name);
    await admin.query(`DROP DATABASE IF EXISTS "${name}" WITH (FORCE)`);
  });
  let attempted = false;
  try {
    await withAdminConnection(adminURL, async admin => {
      await lockDatabaseName(admin, name);
      const existing = await admin.query('SELECT 1 FROM pg_database WHERE datname=$1', [name]);
      if (existing.rowCount !== 0) throw new Error('Disposable database name already exists');
      attempted = true;
      try {
        await admin.query(`CREATE DATABASE "${name}"`);
      } catch (error) {
        // A definite refusal did not create a database. A lost reply may have.
        if (error.severity === 'ERROR') attempted = false;
        throw error;
      }
    });
  } catch (error) {
    if (attempted) {
      try {
        await release();
      } catch {
        throw new Error(`Failed to reconcile disposable database ${name}`, { cause: error });
      }
    }
    throw error;
  }
  const url = new URL(`/${name}`, adminURL);
  return { url, release };
}
