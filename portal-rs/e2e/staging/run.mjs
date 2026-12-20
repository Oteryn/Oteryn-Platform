import { spawnSync } from 'node:child_process';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';
import { stagingOrigin } from './config.mjs';

const args = process.argv.slice(2);
if (!args.includes('--list')) stagingOrigin('PORTAL_STAGING_URL');
const cli = createRequire(import.meta.url).resolve('@playwright/test/cli');
const config = fileURLToPath(new URL('./playwright.config.mjs', import.meta.url));
const result = spawnSync(process.execPath, [cli, 'test', ...args, '--config', config], { stdio: 'inherit' });
if (result.error || result.signal) throw new Error('Staging quality runner did not complete');
process.exitCode = result.status;
