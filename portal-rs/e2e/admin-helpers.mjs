import { spawnSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { expect } from '@playwright/test';
import { csrfRejected, password } from './helpers.mjs';
import { query } from './staff-rbac-helpers.mjs';
import { fixtureProcessEnv } from './staff-fixture-database.mjs';

function seed(entity, args) {
  const target = process.env.CARGO_TARGET_DIR || fileURLToPath(new URL('../target', import.meta.url));
  const binary = process.env.PORTAL_E2E_BINARY || path.resolve(target, 'debug/oteryn-portal');
  const result = spawnSync(binary, ['seed', entity, JSON.stringify(args)], {
    encoding: 'utf8',
    env: fixtureProcessEnv(),
  });
  if (result.status !== 0) throw new Error(`Seed ${entity} failed with exit code ${result.status}`);
  return JSON.parse(result.stdout);
}

export function seedAdminAccount(locale) {
  const account = { email: `admin-e2e-${randomUUID()}@example.invalid`, password: password() };
  return { ...account, id: seed('account', { ...account, locale }).accountId };
}

export function seedAdminMfa(account) {
  return seed('account-mfa', { accountId: account.id, password: account.password }).recoveryCodes;
}

export function adminContext(browser, info) {
  return browser.newContext({
    baseURL: process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443',
    locale: info.project.metadata.locale,
    viewport: info.project.use.viewport,
  });
}

export async function postAdmin(page, path, form) {
  return page.request.post(path, {
    form,
    headers: { origin: new URL(page.url()).origin },
    maxRedirects: 0,
  });
}

export async function roleAction(page, operation, fields, status) {
  // Empty HTTP errors can cause Chromium to commit an error document after
  // the response event. Keep those genuine form submissions in their own tab.
  const screen = status >= 400 ? await page.context().newPage() : page;
  try {
    if (screen !== page) await screen.goto(page.url());
    const button = screen.locator(`button[name="action"][value="${operation}"]`);
    const form = screen.locator('main form').filter({ has: button });
    const needsReason = ['grant', 'revoke', 'create', 'create-grant-role', 'set-permissions'].includes(operation);
    const input = needsReason ? { reason: 'role_assignment', ...fields } : fields;
    for (const [name, value] of Object.entries(input)) {
      const field = form.locator(`[name="${name}"]`);
      if (await field.evaluate(element => element.tagName === 'SELECT')) {
        await field.selectOption(value);
      } else {
        await field.fill(value);
      }
    }
    await csrfRejected(screen, '/admin/roles', { ...input, action: operation });
    const [response] = await Promise.all([
      screen.waitForResponse(response =>
        response.request().method() === 'POST' && new URL(response.url()).pathname === '/admin/roles'),
      // The POST response can precede the error document and its resources.
      // Keep the throwaway tab alive until the navigation has finished loading.
      ...(screen === page ? [] : [screen.waitForEvent('load')]),
      button.click(),
    ]);
    expect(response.status(), `${operation} submission`).toBe(status);
    if (status === 303) await expect(screen).toHaveURL(/\/admin\/roles$/);
  } finally {
    if (screen !== page) await screen.close();
  }
}

export async function accountRoles(account) {
  return (await query(
    'SELECT r.key FROM roles r JOIN account_roles ar ON ar.role_id=r.id WHERE ar.account_id=$1 ORDER BY r.key',
    [account],
  )).map(row => row.key);
}

export async function expectAuditEntry({ action, actor, target, before, after }) {
  const [event] = await query(
    'SELECT request_id, before, after FROM audit_log WHERE action=$1 AND actor=$2 AND target=$3 ORDER BY created_at DESC LIMIT 1',
    [action, actor, target],
  );
  expect(event, action).toMatchObject({ before, after });
  return event;
}

export async function roleAudit(page, lang, details) {
  const event = await expectAuditEntry(details);
  const { action, actor, target } = details;
  await page.goto(`/admin/console/audit?lang=${lang}`);
  const form = page.locator('main form[method=get]');
  for (const [name, value] of Object.entries({
    request_id: event.request_id, admin: actor, operation: action, target,
  })) {
    await form.locator(`[name="${name}"]`).fill(value);
  }
  const [response] = await Promise.all([page.waitForNavigation(), form.getByRole('button').click()]);
  expect(response.status()).toBe(200);
  for (const value of [event.request_id, actor, action, target]) {
    await expect(page.locator('main')).toContainText(value);
  }
}

// Defaults pinned from the built-in role catalog and its seeding migrations.
const viewer = `game.ops.read game.ops.logs.read game.world.read game.node.read game.db.read game.economy.read
  game.sanction.read game.analytics.read game.audit.read`;
const operator = `game.world.ops game.world.config game.node.ops game.db.backup game.ops.write`;
const gameSupport = `game.player.read game.player.moderate game.sanction.write`;
const forumStaff = `forum.moderate forum.thread.create forum.post.create forum.thread.lock forum.thread.pin
  forum.thread.move forum.thread.delete forum.thread.restore forum.thread.edit forum.post.delete forum.post.restore
  forum.post.edit forum.subscription.edit forum.profile.edit`;

export const builtInPermissions = {
  platform_admin: `admin.analytics.view admin.analytics.export admin.rate_limits.view admin.flags.view admin.health.view admin.access admin.roles.manage admin.roles.grant audit.view cms.news.manage
    cms.pages.manage media.manage portal.access portal.announcements.manage portal.settings.manage
    admin.host.lifecycle downloads.manage entitlements.inspect events.manage events.publish support.content.manage support.tickets.manage
    support.reports.manage support.enforcement.manage marketplace.manage products.premium.manage
    payments.reconcile game_catalog.access game_catalog.snapshots.view game_catalog.snapshots.import
    game_catalog.snapshots.activate game_catalog.profiles.manage game_catalog.translations.manage
    game_catalog.overrides.manage wiki.access wiki.articles.manage wiki.categories.manage wiki.publish
    account.security.kick payments.coin_hold.release store.catalog.import store.catalog.activate
    store.codes.generate admin.errors.view admin.errors.resolve admin.errors.ignore admin.system.view status.view
    status.incident.create status.incident.update status.incident.resolve status.maintenance.schedule
    admin.staff_invites.list admin.staff_invites.create admin.staff_invites.revoke mail.outbox.view mail.outbox.retry
    mail.outbox.retry_batch mail.outbox.cancel newsletter.view newsletter.compose newsletter.test newsletter.send
    registration.policy.view registration.policy.manage players.account.edit.email players.account.edit.display-name
    players.account.edit.locale players.account.edit.public-account-association players.account.edit.public-status-visible
    players.account.edit.character-profiles-hidden puzzles.publish ${forumStaff} forum.board.create forum.board.edit
    account.email.edit account.status.edit account.flags.edit admin.data.view admin.data.manage`,
  security_admin: `admin.access admin.roles.manage admin.roles.grant audit.view`,
  content_editor: `cms.news.manage cms.pages.manage media.manage portal.announcements.manage events.manage events.publish
    support.content.manage wiki.access wiki.articles.manage wiki.categories.manage wiki.publish admin.access
    portal.access newsletter.view newsletter.compose newsletter.test`,
  support: `admin.access support.tickets.manage support.reports.manage`,
  moderator: `admin.access support.reports.review support.enforcement.manage marketplace.manage account.security.kick
    ${forumStaff}`,
  operations: `admin.access downloads.manage portal.access portal.settings.manage game_catalog.access
    game_catalog.snapshots.view game_catalog.snapshots.import game_catalog.snapshots.activate
    game_catalog.profiles.manage game_catalog.translations.manage game_catalog.overrides.manage`,
  game_viewer: `admin.access ${viewer}`,
  game_support: `admin.access ${viewer} ${gameSupport}`,
  game_master_senior: `admin.access ${viewer} ${gameSupport} game.player.manage game.player.value.write game.sanction.ban game.world.events
    game.economy.moderate game.sanction.enforce game.player.rename.staff game.player.outfit.correct
    game.player.item.compensate game.player.item.confiscate game.player.deletion.status.read
    game.player.transfer.placement`,
  game_operator: `admin.access ${viewer} ${operator}`,
  game_admin: `admin.access ${viewer} ${operator} game.world.admin game.node.admin game.db.admin game.staff.admin
    ops.playerdata_binding_conflict.read`,
  game_dba: `admin.access game.db.read game.db.backup game.db.query game.analytics.sql`,
  game_analyst: `admin.access game.analytics.read game.analytics.player game.analytics.sql game.analytics.export`,
  game_security: `admin.access game.analytics.read game.analytics.player game.analytics.sql game.analytics.export game.analytics.relink
    game.audit.read game.sanction.read`,
  game_release: `admin.access game.node.deploy`,
};

// Catalogued permissions that no built-in role holds by default.
const unassignedPermissions = `mail.outbox.recipient mail.operational.compose mail.operational.review
  admin.integrity.manage admin.integrity.sensitive support.character-cases.review`;

export const permissionCatalog = [...new Set(
  [...Object.values(builtInPermissions), unassignedPermissions].flatMap(value => value.split(/\s+/)),
)].sort();
