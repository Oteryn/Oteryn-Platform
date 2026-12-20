function required(name) {
  const value = process.env[name];
  if (!value) throw new Error(`Set ${name} for the deployed staging fixture`);
  return value;
}

function origin(name) {
  let url;
  try {
    url = new URL(required(name));
  } catch {
    throw new Error(`${name} must be an HTTPS staging origin`);
  }
  if (url.protocol !== 'https:' || new Set(['localhost', '[::1]']).has(url.hostname)
      || /^\d+\.\d+\.\d+\.\d+$/.test(url.hostname) || url.href !== `${url.origin}/`) {
    throw new Error(`${name} must be an HTTPS staging origin`);
  }
  return url.origin;
}

const uuid = /^(?!00000000-0000-0000-0000-000000000000$)[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;

export function stagingFixture() {
  const listing = required('STAGING_BAZAAR_DRAFT_ID');
  const missingListing = required('STAGING_BAZAAR_MISSING_ID');
  if (!uuid.test(listing) || !uuid.test(missingListing) || listing === missingListing) {
    throw new Error('Provide distinct canonical staging listing IDs');
  }
  return {
    listing,
    missingListing,
    publicOrigin: origin('STAGING_BASE_URL'),
    staffOrigin: origin('STAGING_STAFF_BASE_URL'),
    playerState: required('STAGING_PLAYER_STORAGE_STATE'),
    staffState: required('STAGING_MARKETPLACE_STORAGE_STATE'),
    deniedState: required('STAGING_NON_MARKETPLACE_STORAGE_STATE'),
  };
}
