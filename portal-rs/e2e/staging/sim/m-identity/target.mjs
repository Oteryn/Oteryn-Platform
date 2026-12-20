import { isIP } from 'node:net';

const configured = process.env.STAGING_IDENTITY_URL;
const url = configured && URL.parse(configured);
if (configured && (!url || url.protocol !== 'https:' || url.href !== url.origin + '/'
    || isIP(url.hostname.replace(/^\[|\]$/g, ''))
    || !url.hostname.includes('.') || url.hostname.replace(/\.$/, '').endsWith('.localhost'))) {
  throw new Error('STAGING_IDENTITY_URL must be a deployed staging HTTPS origin.');
}
if (!url && !process.argv.includes('--list')) {
  throw new Error('Set STAGING_IDENTITY_URL to the deployed staging HTTPS origin.');
}

export const origin = url?.origin;

const id = process.env.STAGING_CF_ACCESS_CLIENT_ID;
const secret = process.env.STAGING_CF_ACCESS_CLIENT_SECRET;
if (Boolean(id) !== Boolean(secret)) {
  throw new Error('Supply both staging Cloudflare Access variables together.');
}
export const access = id
  ? { 'CF-Access-Client-Id': id, 'CF-Access-Client-Secret': secret }
  : {};
