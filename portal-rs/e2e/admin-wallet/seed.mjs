import { expect } from '../fixtures.mjs';
import { uuid7 } from '../game-sim-helpers.mjs';
import { seedAccount, seedEntity } from '../security/auth-fixtures.mjs';
import { loginWithRecoveryCode, query } from '../staff-rbac-helpers.mjs';

export async function seedStaff(page, lang, role, permission) {
  const account = await seedAccount(lang);
  const { recoveryCodes: [code] } = await seedEntity('account-mfa', {
    accountId: account.id, password: account.password,
  });
  // The seed CLI assigns only built-in roles. These two test roles grant
  // access to Commerce with exactly one permission inside that panel.
  expect(await query(
    `WITH role AS (
       INSERT INTO roles (key) VALUES ($1) RETURNING id
     ), permissions AS (
       INSERT INTO role_permissions (role_id, permission)
       SELECT id, unnest(ARRAY['admin.access', $2]::text[]) FROM role
     )
     INSERT INTO account_roles (account_id, role_id)
     SELECT $3, id FROM role RETURNING account_id`,
    [`${role}_${account.id.replaceAll('-', '')}`, permission, account.id],
  )).toEqual([{ account_id: account.id }]);
  await loginWithRecoveryCode(page, lang, account, code);
  await expect(page).toHaveURL(new RegExp(`/${lang}/$`));
  return account;
}

export async function seedCoins(account, amount) {
  const operationId = uuid7();
  expect(await seedEntity('coin-credit', { accountId: account.id, amount, operationId }))
    .toMatchObject({ accountId: account.id, amount, operationId });
}
