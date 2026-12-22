// The suites that Portal RS E2E runs beside the main corpus, nightly and on manual dispatch.
// ci-suites-run.mjs starts them; ci-suites.test.mjs checks that every spec file is in the main
// corpus, selected by a profile here, or listed in notInCi.
import { randomBytes } from 'node:crypto';
import { characterSourceAuthority } from './game-closure-producer.mjs';

const coinPackage = (id, coins, seconds) => JSON.stringify([{
  id, title: 'CI sandbox coins', coins,
  price: { minor_units: 250, currency: 'PLN', exponent: 2 }, valid_for_seconds: seconds,
}]);
const sandboxCoins = coinPackage('019a0000-0000-7000-8000-000000003001', 1234, 120);
const webhookSecret = randomBytes(32).toString('hex');
const oauthCallback = ['https://localhost:18443/__oauth/callback'];

// `authz/run.mjs all` takes over an hour per project, so each project runs in five legs of its own.
// `matrix` and `sessions` take 40 to 50 minutes each on a hosted runner; a leg stops after 60.
const authzSpecs = {
  actors: ['actor-cases'],
  access: ['browser-boundaries', 'credentials', 'package-panels', 'store-codes', 'termination', 'wiki'],
  matrix: ['matrix'],
  protected: ['protected'],
  sessions: ['sessions'],
};
const authzAll = ['en-390', 'pl-390', 'en-1440', 'pl-1440'].flatMap(project =>
  Object.entries(authzSpecs).map(([group, specs]) => {
    const args = [...specs.map(spec => `authz/${spec}.spec.mjs`), '--project', project];
    return {
      name: `authz ${group} ${project}`, config: 'authz/all.config.mjs',
      command: ['authz/run.mjs', 'all', ...args], args,
    };
  }));

// A profile runs one Playwright config. Without `command` the runner starts `launch`
// (local.mjs by default), waits for it, and passes its env.json to run.mjs. A `command`
// starts its own stack and Playwright. `args` selects the tests; a command already
// selects them itself, so there they only describe the selection for the listing.
// `listEnv` holds what a config needs to be listed without a stack. `privateOutput` leaves
// the evidence in the private scratch that the command chose, out of the uploaded artifact.
export const profiles = [
  { name: 'abuse', config: 'abuse/playwright.config.mjs', command: ['abuse/run.mjs'], env: { PORTAL_E2E_ABUSE_KEEP_LOGS: '1' } },
  {
    name: 'account-flows', config: 'account-flows/playwright.config.mjs',
    launch: ['account-flows/start.sh', '$PORTAL_E2E_BINARY'],
    env: { PORTAL_E2E_ACCOUNT_TURNSTILE: 'off' },
  },
  {
    name: 'admin-wallet', config: 'admin-wallet/playwright.config.mjs',
    env: {
      PORTAL_COIN_PACKAGES: sandboxCoins,
      PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET: webhookSecret,
      OTERYN_COIN_MATURITY_ENABLED: 'true',
      OTERYN_WALLET_SENSITIVE_HOLD_HOURS: '24',
    },
  },
  { name: 'api', config: 'api/playwright.config.mjs', command: ['api/run.mjs'] },
  ...authzAll,
  { name: 'authz unavailable', config: 'authz/checkout-unavailable.config.mjs', command: ['authz/run.mjs', 'unavailable'] },
  { name: 'authz bazaar', config: 'authz/bazaar.config.mjs', command: ['authz/run.mjs', 'bazaar'] },
  { name: 'authz gateway', config: 'authz/gateway-credentials.config.mjs', command: ['authz/run.mjs', 'gateway'] },
  {
    name: 'bazaar funding', config: 'bazaar/funding.config.mjs',
    env: { OTERYN_BAZAAR_TIBIA_FUNDING: 'true' },
  },
  {
    name: 'bazaar-flows auctions', config: 'bazaar-flows/playwright.config.mjs',
    args: ['character-auctions.spec.mjs', 'scoped-bid.spec.mjs'],
    env: { OTERYN_COIN_OP_AUTH_ENABLED: 'true', OTERYN_BAZAAR_TIBIA_FUNDING: 'true' },
  },
  {
    name: 'bazaar-flows maturity', config: 'bazaar-flows/playwright.config.mjs',
    args: ['maturity.spec.mjs'],
    env: {
      PORTAL_COIN_PACKAGES: sandboxCoins,
      PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET: webhookSecret,
      OTERYN_COIN_MATURITY_ENABLED: 'true',
      OTERYN_COIN_OP_AUTH_ENABLED: 'true',
    },
  },
  {
    name: 'collection', config: 'collection/playwright.config.mjs',
    command: ['collection/run.mjs'], args: ['--grep', '@read-enabled'],
  },
  {
    name: 'collection read-disabled', config: 'collection/playwright.config.mjs',
    command: ['collection/run.mjs', '--read-disabled'], args: ['--grep', '@read-disabled'],
  },
  {
    name: 'crawl', config: 'crawl/playwright.config.mjs', command: ['crawl/run.mjs'], privateOutput: true,
    listEnv: {
      PORTAL_E2E_ORIGIN: 'https://localhost:18443',
      PORTAL_E2E_CRAWL_PROXY: 'http://127.0.0.1:9',
      PORTAL_E2E_CRAWL_OUTPUT: 'test-results/crawl',
    },
  },
  { name: 'double-submit', config: 'double-submit/playwright.config.mjs' },
  { name: 'expiry', config: 'expiry/playwright.config.mjs', launch: ['expiry/launch.mjs'], privateOutput: true },
  {
    name: 'game-reads', config: 'game-reads.playwright.config.mjs',
    command: ['node_modules/@playwright/test/cli.js', 'test', '--config', 'game-reads.playwright.config.mjs'],
  },
  {
    name: 'login burst', config: 'login-burst/playwright.config.mjs',
    command: ['node_modules/@playwright/test/cli.js', 'test', '--config', 'login-burst/playwright.config.mjs'],
    // The workflow builds one portal for all suites. The report has to say that it is no release build.
    env: { PORTAL_E2E_BURST_BUILD: 'dev profile, not a release build' },
  },
  {
    name: 'money', config: 'money/playwright.config.mjs',
    env: {
      PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY: 'store.money.e2e.oteryn.test',
      PRODUCTS_ENTITLEMENTS_STORE_SOURCE_AUTHORITY: 'oteryn-game/store-consumer',
      PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS: '["ITEM","SERVICE","COSMETIC"]',
      PRODUCTS_ENTITLEMENTS_STORE_PURCHASES_PER_ACCOUNT_PER_MINUTE: '60',
      // The portal checkout checks the buyer's character only when a Game roster producer is known.
      PORTAL_LCFA_INTERNAL_IDENTITY: 'roster.money.e2e.oteryn.test',
      // The portal rename that excludes a Store rename of the same character.
      OTERYN_CHARACTER_SERVICES_ENABLED: 'true',
      OTERYN_CHARACTER_SERVICES_COMMAND_AUTHORITY: characterSourceAuthority,
      OTERYN_CHARACTER_SERVICES_PROJECTION_AUTHORITY: 'money-e2e',
      OTERYN_CHARACTER_SERVICES_CLOCK_UNCERTAINTY_SECONDS: '1',
      OTERYN_CHARACTER_RENAME_PRODUCT_ID: 'character.rename',
      OTERYN_CHARACTER_RENAME_PRODUCT_VERSION: '1',
      OTERYN_CHARACTER_RENAME_PRICE: '70',
    },
  },
  {
    name: 'ownership', config: 'ownership/playwright.config.mjs',
    env: {
      OTERYN_CHARACTER_SERVICES_ENABLED: 'true',
      // The browser offers a command only for the authority of the private listener.
      OTERYN_CHARACTER_SERVICES_COMMAND_AUTHORITY: characterSourceAuthority,
      OTERYN_CHARACTER_SERVICES_PROJECTION_AUTHORITY: 'ownership-e2e',
      OTERYN_CHARACTER_SERVICES_CLOCK_UNCERTAINTY_SECONDS: '1',
      OTERYN_CHARACTER_RENAME_PRODUCT_ID: 'character.rename',
      OTERYN_CHARACTER_RENAME_PRODUCT_VERSION: '1',
      OTERYN_CHARACTER_RENAME_PRICE: '70',
      PORTAL_OAUTH_CONFIG: JSON.stringify({ enabled: true, clients: [
        { client_id: 'e2e-local', redirect_uris: oauthCallback },
        { client_id: '019a0000-0000-7000-8000-0000000c11e7', redirect_uris: oauthCallback },
      ] }),
      PORTAL_COIN_PACKAGES: coinPackage('019a0000-0000-7000-8000-0000000c0100', 735, 120),
    },
  },
  { name: 'public-flows', config: 'public-flows/playwright.config.mjs' },
  {
    name: 'sec-headers with-mfa', config: 'sec-headers/playwright.config.mjs',
    launch: ['sec-headers/launch.sh', 'with-mfa'],
  },
  {
    name: 'sec-headers without-mfa', config: 'sec-headers/playwright.config.mjs',
    launch: ['sec-headers/launch.sh', 'without-mfa'],
    listEnv: { PORTAL_E2E_SEC_HEADERS_MODE: 'without-mfa' },
  },
  {
    name: 'staff-host', config: 'staff-host/playwright.config.mjs',
    launch: ['harness.mjs'],
    env: {
      PORTAL_E2E_BROWSER_HTTPS_PORT: '18443',
      OTERYN_PUBLIC_ORIGIN: 'https://localhost:18443', OTERYN_ADMIN_HOST: '127.0.0.1:18443',
      OTERYN_ACCOUNT_LOGIN: 'true', OTERYN_ACCOUNT_MFA: 'true', OTERYN_ACCOUNT_PASSKEYS: 'true',
      OTERYN_ADMIN_PANEL: 'true', OTERYN_ADMIN_CONSOLE: 'true', OTERYN_REPORTS_ENABLED: 'true',
      OTERYN_ADMIN_ANALYTICS_PRESENT: 'true', OTERYN_ADMIN_ANALYTICS_AUTHORITY: 'e2e-local',
      OTERYN_ADMIN_ANALYTICS_PRIVACY: 'e2e-local',
    },
  },
  {
    name: 'wallet-flows', config: 'wallet-flows/playwright.config.mjs',
    env: {
      PORTAL_COIN_PACKAGES: sandboxCoins,
      PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET: webhookSecret,
      OTERYN_COIN_MATURITY_ENABLED: 'true',
      OTERYN_COIN_OP_AUTH_ENABLED: 'true',
      OTERYN_WALLET_SENSITIVE_HOLD_HOURS: '24',
      PORTAL_GAME_RESTORE_NOTICE_ENABLED: 'false',
      PRODUCTS_ENTITLEMENTS_STORE_SOURCE_AUTHORITY: 'oteryn-platform-e2e',
      PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY: 'store.wallet.e2e.oteryn.test',
      PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS: '["PREMIUM_TIME"]',
      // The Store sells Premium only when a Game roster producer is known and the Game can read Premium snapshots.
      PORTAL_LCFA_INTERNAL_IDENTITY: 'roster.wallet.e2e.oteryn.test',
      PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_ENABLED: 'true',
      PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_MTLS_CLIENT_IDENTITY: 'premium.wallet.e2e.oteryn.test',
      PLATFORM_BUILD_REVISION: '0'.repeat(40),
    },
    // The spec reads this file when it is imported; any JSON object will do for the listing.
    listEnv: { PORTAL_E2E_OUTBOX_ENV: 'package.json' },
  },
  { name: 'worker-jobs', config: 'worker-jobs/playwright.config.mjs', command: ['worker-jobs/run.mjs'], privateOutput: true },
];

// Spec files that this workflow does not start, by path or directory, each with its reason.
export const notInCi = {
  'live/': 'Reads the public production site.',
  'prod/monitor.spec.mjs': 'Checks the production site; prod-synthetic-monitor.yml runs it.',
  'prod/privacy.seeded.spec.mjs': 'Needs an account seeded by hand on a running portal (prod/README.md).',
  'staging/': 'Needs the staging deployment and its test accounts.',
};

// The profiles of one leg run one after another; a leg took at most about 40 minutes locally.
export const legs = {
  'public-flows': ['public-flows', 'collection', 'collection read-disabled', 'staff-host', 'authz gateway'],
  crawl: ['crawl', 'admin-wallet'],
  'bazaar-flows': ['bazaar-flows auctions', 'bazaar-flows maturity', 'sec-headers with-mfa', 'sec-headers without-mfa', 'api'],
  money: ['bazaar funding', 'money'],
  'account-flows': ['account-flows', 'wallet-flows'],
  expiry: ['expiry', 'worker-jobs'],
  abuse: ['abuse', 'game-reads', 'ownership'],
  authz: ['authz bazaar', 'authz unavailable', 'double-submit'],
  // Alone on its runner, so no other suite shifts the measured times.
  'login-burst': ['login burst'],
  ...Object.fromEntries(authzAll.map(({ name }) => [name.replaceAll(' ', '-'), [name]])),
};
