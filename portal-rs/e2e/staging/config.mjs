export function stagingOrigin(variable) {
  let url;
  try {
    url = new URL(process.env[variable]);
  } catch {
    throw new Error(`${variable} must name a deployed staging HTTPS origin`);
  }
  if (url.protocol !== 'https:' || url.username || url.password || url.pathname !== '/' || url.search || url.hash) {
    throw new Error(`${variable} must name a deployed staging HTTPS origin`);
  }
  return url.origin;
}

export const actors = [
  'anonymous', 'player', 'platform_admin', 'security_admin', 'content_editor',
  'support', 'moderator', 'operations', 'game_viewer', 'game_support',
  'game_master_senior', 'game_operator', 'game_admin', 'game_dba',
  'game_analyst', 'game_security', 'game_release',
];
