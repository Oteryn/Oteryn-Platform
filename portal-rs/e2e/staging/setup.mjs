import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { accessHeaders } from './transport.mjs';

export default async function setup() {
  accessHeaders();
  const directory = await mkdtemp(join(tmpdir(), 'oteryn-staging-registration-'));
  process.env.OTERYN_BLACKBOX_SLOTS = directory;
  return () => rm(directory, { recursive: true, force: true });
}
