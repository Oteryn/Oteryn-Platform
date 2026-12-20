const configured = process.env.STAGING_BASE_URL;
let url;
try {
  url = new URL(configured);
} catch {
  throw new Error('Set STAGING_BASE_URL to the deployed staging HTTPS origin');
}
if (url.protocol !== 'https:' || url.username || url.password || url.href !== `${url.origin}/`
    || !url.hostname.includes('.') || /^[0-9.]+$/.test(url.hostname) || url.hostname.endsWith('.localhost')) {
  throw new Error('STAGING_BASE_URL must be a deployed HTTPS origin without a path or credentials');
}
export const origin = url.origin;
