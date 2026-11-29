import { test, expect } from '../fixtures.mjs';
import { uuid7 } from '../game-sim-helpers.mjs';
import { csrfRejected, login, logout, password, seedPasswordRange, submit } from '../helpers.mjs';
import { otherBrowser, seedAccount } from '../security/auth-fixtures.mjs';
import { query } from '../staff-rbac-helpers.mjs';
import { seedCoins, seedStaff } from './seed.mjs';

const commerce = '/admin/commerce';
const consolePath = `${commerce}/wallet`;
const consoleURL = account => `${consolePath}?account=${account.id}`;
const commands = ['freeze-outgoing', 'lift-recovery-hold', 'unfreeze-outgoing', 'reverse-transfer'];
const freezeFields = { reason_code: 'review', reason: 'Outgoing activity requires review' };
const transferable = 80;
const amount = 25;
const holdHours = 24;

const copy = {
  en: {
    title: 'Account wallet', transferable: 'Transferable', pending: 'Pending', reserved: 'Reserved',
    freeze: 'Outgoing freeze', hold: 'Recovery hold', deadline: 'Recovery hold deadline (UTC)',
    active: 'Active', inactive: 'Inactive', lifted: 'Recovery hold lifted', paid: 'Paid',
    denied: 'This action is not permitted.',
    frozen: 'Outgoing coins are frozen on this account. Contact support for help.',
    held: /^Outgoing coins are on hold until /,
  },
  pl: {
    title: 'Portfel konta', transferable: 'Dostępne do przelewu', pending: 'Oczekujące',
    reserved: 'Zarezerwowane', freeze: 'Blokada operacji wychodzących',
    hold: 'Blokada po odzyskaniu dostępu',
    deadline: 'Termin wygaśnięcia blokady po odzyskaniu dostępu (UTC)',
    active: 'Aktywna', inactive: 'Nieaktywna', lifted: 'Zniesiono blokadę po odzyskaniu dostępu',
    paid: 'Opłacona', denied: 'Brak uprawnień do tej czynności.',
    frozen: 'Wysyłanie monet z tego konta jest zablokowane. Skontaktuj się z pomocą.',
    held: /^Wysyłanie monet jest wstrzymane do /,
  },
};

const value = (page, label) => page.getByText(label, { exact: true }).and(page.locator('main dt')).locator('+ dd');
const formAt = path => `main form[action="${path}"]`;
const responseFor = (page, path, method) => page.waitForResponse(
  response => new URL(response.url()).pathname === path && response.request().method() === method,
);

async function openWallet(page, account, lang) {
  expect((await page.goto(commerce)).status()).toBe(200);
  const lookup = page.locator(formAt(consolePath));
  await lookup.locator('[name=account]').fill(account.id);
  const response = responseFor(page, consolePath, 'GET');
  await lookup.getByRole('button').click();
  expect((await response).status(), 'staff Wallet lookup').toBe(200);
  await expect(page).toHaveURL(consoleURL(account));
  await expect(page.getByRole('heading', { level: 1 })).toHaveText(copy[lang].title);
  await expect(page.locator('main > p')).toContainText(account.id);
}

async function buyPendingLot(page, lang, sender) {
  const packages = JSON.parse(process.env.PORTAL_COIN_PACKAGES || '[]');
  expect(packages, 'configure one sandbox coin package on the local launcher').toHaveLength(1);
  const [{ coins }] = packages;
  const checkout = `/${lang}/panel/payments/coin-checkout`;
  expect((await page.goto(checkout)).status()).toBe(200);
  await submit(page, 'main form:has(input[name=action][value=quote])');
  await submit(page, 'main form:has(input[name=action][value=order])');
  await expect(page).toHaveURL(/\/native-account\/coin-checkout\/[0-9a-f-]+\?lang=(en|pl)$/);
  const purchaseId = new URL(page.url()).pathname.split('/').at(-1);
  await submit(page, 'main form:has(input[name=action][value=pay])');
  await expect(page.locator('[data-payment-state]')).toHaveText(copy[lang].paid);
  const lots = await query(
    'SELECT matures_at FROM wallet_purchase_lots WHERE account_id=$1 AND purchase_id=$2 AND matures_at > now()',
    [sender.id, purchaseId],
  );
  expect(lots).toHaveLength(1);
  return { purchaseId, coins, date: lots[0].matures_at.toISOString().slice(0, 10) };
}

async function recover(page, lang, account) {
  const manage = `/${lang}/account/recovery-key`;
  expect((await page.goto(manage)).status()).toBe(200);
  await submit(page, 'main form', { current_password: account.password });
  const key = (await page.locator('.op-code').innerText()).trim();
  expect(key.length).toBeGreaterThan(30);
  await submit(page, 'main form', { current_password: account.password, recovery_key: key });
  await expect(page.locator('.op-code')).toHaveCount(0);
  await logout(page, lang);

  const path = `/${lang}/recovery-key`;
  expect((await page.goto(path)).status()).toBe(200);
  const next = password();
  await seedPasswordRange(next);
  const response = responseFor(page, path, 'POST');
  await submit(page, 'main form', {
    email: account.email, recovery_key: key, password: next, password_confirmation: next,
  });
  expect((await response).status(), 'recovery key accepted').toBe(302);
  await expect(page).toHaveURL(`/${lang}/login`);
  await login(page, lang, { ...account, password: next });
  await expect(page).toHaveURL(new RegExp(`/${lang}/$`));

  const events = await query(
    "SELECT created_at FROM account_recovery_key_events WHERE account_id=$1 AND kind='used'",
    [account.id],
  );
  expect(events).toHaveLength(1);
  return new Date(events[0].created_at.getTime() + holdHours * 3_600_000);
}

async function transfer(page, lang, recipient, status) {
  const path = `/${lang}/shop/transfer`;
  expect((await page.goto(path)).status()).toBe(200);
  const form = formAt(path);
  const operation = await page.locator(form).locator('[name=operation]').inputValue();
  const response = responseFor(page, path, 'POST');
  await submit(page, form, { recipient: recipient.id, amount: String(amount) });
  expect((await response).status(), 'player transfer response').toBe(status);
  return operation;
}

async function expectRefusal(page, lang, sender, recipient, message) {
  await transfer(page, lang, recipient, 403);
  await expect(page.getByRole('status')).toHaveText(message);
  expect(await query('SELECT id FROM wallet_transfers WHERE sender_id=$1', [sender.id])).toEqual([]);
}

async function staffAction(page, account, command, fields) {
  const path = `${commerce}/${command}`;
  const form = formAt(path);
  const requestId = await page.locator(form).locator('[name=request_id]').inputValue();
  const response = responseFor(page, path, 'POST');
  await submit(page, form, fields);
  expect((await response).status(), command).toBe(303);
  await expect(page).toHaveURL(consoleURL(account));
  return requestId;
}

test('wallet ops can inspect funds and lift recovery independently of a staff freeze', async ({ page, browser }, info) => {
  const lang = info.project.metadata.locale;
  const text = copy[lang];
  const sender = await seedAccount(lang);
  const recipient = await seedAccount(lang);
  await seedCoins(sender, transferable);
  await login(page, lang, sender);
  await expect(page).toHaveURL(new RegExp(`/${lang}/$`));
  const lot = await buyPendingLot(page, lang, sender);
  const deadline = await recover(page, lang, sender);

  const staffContext = await otherBrowser(browser, info);
  try {
    const admin = await staffContext.newPage();
    const staff = await seedStaff(admin, lang, 'wallet_ops', 'marketplace.manage');

    await test.step('open the seeded Wallet and inspect the balance split, lot and active recovery hold', async () => {
      await openWallet(admin, sender, lang);
      await expect(value(admin, text.transferable)).toHaveText(String(transferable));
      await expect(value(admin, text.pending)).toHaveText(String(lot.coins));
      await expect(value(admin, text.reserved)).toHaveText('0');
      const lots = admin.locator('section[aria-labelledby=wallet-lots]');
      await expect(lots.getByRole('listitem')).toHaveCount(1);
      await expect(lots.getByRole('listitem')).toContainText(`${lot.coins} · test / test:sandbox`);
      await expect(lots.getByRole('listitem')).toContainText(lot.purchaseId);
      await expect(lots.locator('time')).toHaveAttribute('datetime', lot.date);
      await expect(value(admin, text.freeze)).toHaveText(text.inactive);
      await expect(value(admin, text.hold)).toHaveText(text.active);
      const time = value(admin, text.deadline).locator('time');
      await expect(time).toBeVisible();
      expect(new Date(await time.getAttribute('datetime'))).toEqual(deadline);
      await expectRefusal(page, lang, sender, recipient, text.held);
    });

    await test.step('freeze outgoing and show the player the freeze refusal', async () => {
      await staffAction(admin, sender, 'freeze-outgoing', freezeFields);
      await expect(value(admin, text.freeze)).toHaveText(text.active);
      await expectRefusal(page, lang, sender, recipient, text.frozen);
    });

    await test.step('lift the hold early, record the reason, and keep the freeze in effect', async () => {
      const reason = 'Recovery verified with the account holder';
      const requestId = await staffAction(admin, sender, 'lift-recovery-hold', { reason });
      const audit = admin.locator('section[aria-labelledby=wallet-audit] li').filter({
        has: admin.getByRole('heading', { name: text.lifted, exact: true }),
      });
      for (const detail of [staff.id, sender.id, requestId, reason]) {
        await expect(audit.getByText(detail, { exact: true })).toBeVisible();
      }
      expect(await query(
        `SELECT actor, action, target, after->>'reason' AS reason,
                (after->>'credential_events_lifted')::int AS lifted, created_at < $2 AS early
         FROM audit_log WHERE request_id=$1 AND action='wallet.recovery_hold_lifted'`,
        [requestId, deadline],
      )).toEqual([{
        actor: staff.id, action: 'wallet.recovery_hold_lifted', target: sender.id,
        reason, lifted: 1, early: true,
      }]);
      await expect(value(admin, text.hold)).toHaveText(text.inactive);
      await expect(value(admin, text.deadline)).toHaveCount(0);
      await expect(value(admin, text.freeze)).toHaveText(text.active);
      await expectRefusal(page, lang, sender, recipient, text.frozen);
    });

    await test.step('unfreeze and complete one transfer', async () => {
      await staffAction(admin, sender, 'unfreeze-outgoing', { reason: 'Outgoing activity review complete' });
      await expect(value(admin, text.freeze)).toHaveText(text.inactive);
      await expect(value(admin, text.hold)).toHaveText(text.inactive);
      const id = await transfer(page, lang, recipient, 303);
      await expect(page).toHaveURL(`/${lang}/shop/history`);
      expect(await query(
        'SELECT id, sender_id, recipient_id, amount::int FROM wallet_transfers WHERE sender_id=$1',
        [sender.id],
      )).toEqual([{ id, sender_id: sender.id, recipient_id: recipient.id, amount }]);
      await admin.reload();
      await expect(value(admin, text.transferable)).toHaveText(String(transferable - amount));
      await expect(value(admin, text.pending)).toHaveText(String(lot.coins));
    });
  } finally {
    await staffContext.close();
  }
});

test('Commerce staff without Wallet permissions receive 403 on every Wallet console route', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const account = await seedAccount(lang);
  await seedStaff(page, lang, 'premium_ops', 'products.premium.manage');
  expect((await page.goto(commerce)).status()).toBe(200);
  await expect(page.locator(formAt(consolePath))).toHaveCount(0);
  const csrf = await page.locator(`${formAt(`${commerce}/grant`)} input[name=_csrf]`).inputValue();
  expect(csrf).not.toBe('');
  const headers = { origin: new URL(page.url()).origin, 'accept-language': lang };
  const lookup = await page.request.get(consoleURL(account), { headers, maxRedirects: 0 });
  expect(lookup.status()).toBe(403);
  expect(await lookup.text()).toContain(`<h1>${copy[lang].denied}</h1>`);

  for (const command of commands) {
    const path = `${commerce}/${command}`;
    const response = await page.request.post(path, {
      form: {
        _csrf: csrf, request_id: uuid7(), wallet_account: account.id,
        target: command === 'reverse-transfer' ? uuid7() : account.id,
        ...(command === 'freeze-outgoing' ? freezeFields : { reason: 'Review completed by staff' }),
      },
      headers,
      maxRedirects: 0,
    });
    expect(response.status(), `POST ${path} without Wallet permission`).toBe(403);
    expect(await response.text()).toContain(`<h1>${copy[lang].denied}</h1>`);
  }
});

test('a Wallet operator POST without a CSRF token cannot freeze the account', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const account = await seedAccount(lang);
  await seedStaff(page, lang, 'wallet_ops', 'marketplace.manage');
  await openWallet(page, account, lang);
  const path = `${commerce}/freeze-outgoing`;
  const fields = await page.locator(formAt(path)).evaluate(form => Object.fromEntries(new FormData(form)));
  await csrfRejected(page, path, { ...fields, ...freezeFields });

  expect(await query('SELECT 1 FROM wallet_outgoing_guards WHERE account_id=$1', [account.id])).toEqual([]);
  expect(await query('SELECT 1 FROM audit_log WHERE request_id=$1', [fields.request_id])).toEqual([]);
  expect((await page.reload()).status()).toBe(200);
  await expect(value(page, copy[lang].freeze)).toHaveText(copy[lang].inactive);
});
