function stagingOrigin(variable) {
  const value = process.env[variable];
  if (!value) return undefined;

  const url = URL.parse(value);
  if (!url || url.protocol !== 'https:' || url.username || url.password
    || url.pathname !== '/' || url.search || url.hash) {
    throw new Error(`${variable} must be an HTTPS staging origin`);
  }
  return url.origin;
}

export const origin = stagingOrigin('STAGING_PORTAL_URL');
export const downloadsOrigin = stagingOrigin('STAGING_DOWNLOADS_URL') ?? origin;
