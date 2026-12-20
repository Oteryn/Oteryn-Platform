import {
  expect, newEmail, newPassword, signup, submitRegistration, test, tr, verifyPlayer,
} from './helpers.mjs';

test('registration rejects mismatched passwords in both languages', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const malformed = await submitRegistration(page, lang, {
    email: newEmail(), password: newPassword(), password_confirmation: newPassword(),
  });
  expect(malformed.status(), 'mismatched registration passwords').toBe(422);
  await expect(page.locator('#password_confirmation')).toHaveAttribute('aria-invalid', 'true');
  await expect(page.locator('main [role=alert]').filter({
    hasText: tr(lang, 'Popraw poniższe pola.', 'Please correct the fields below.'),
  })).toBeVisible();
});

test('valid registration reaches the check-inbox page', async ({ page }, info) => {
  await signup(page, info.project.metadata.locale);
});

test('verification mail activates a freshly registered player', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  await verifyPlayer(page, lang, await signup(page, lang));
});
