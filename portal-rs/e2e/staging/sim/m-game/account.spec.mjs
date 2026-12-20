import { setTimeout as delay } from 'node:timers/promises';
import {
  check, expect, labels, register, signIn, test, verificationLink,
} from './helpers.mjs';

test('Fresh player registration and sign-in', async ({ request, screen }, info) => {
  const { lang } = info.project.metadata;
  const t = labels(lang);
  check(await screen.goto(`/${lang}/login`), 200);
  const registration = screen.locator(`main a[href="/${lang}/register"]`);
  await registration.click();
  await expect(screen).toHaveURL(new RegExp(`/${lang}/register$`));
  await expect(screen.locator('main h1')).toHaveText(t('Utwórz konto', 'Create an account'));
  await screen.locator('main form button[type=submit]').click();
  await expect(screen).toHaveURL(new RegExp(`/${lang}/register$`));
  await expect(screen.locator('main input[name=email]:invalid')).toBeVisible();

  let player = await register(screen, lang);
  if (player.response.status() === 429) {
    await delay(65_000);
    await screen.goto(`/${lang}/register`);
    player = await register(screen, lang);
  }
  check(player.response, 303);
  await expect(screen).toHaveURL(new RegExp(`/${lang}/register/check-inbox$`));
  await expect(screen.locator('main')).toContainText(t(
    'Sprawdź skrzynkę odbiorczą. Jeśli możemy wysłać wiadomość, znajdziesz w niej dalsze kroki.',
    'Check your inbox for an e-mail with the next steps.',
  ));
  check(await screen.reload(), 200);

  await signIn(screen, lang, player);
  await expect(screen).toHaveURL(new RegExp(`/${lang}/login$`));
  await expect(screen.locator('main')).toContainText(t(
    'Podane dane logowania są nieprawidłowe.', 'The provided credentials are invalid.',
  ));

  try {
    await screen.goto(await verificationLink(request, player.email, player.since));
    await screen.locator('main input[name=password]').fill(player.password);
    await screen.getByRole('button', { name: t('Potwierdź adres e-mail', 'Verify e-mail address') }).click();
    await expect(screen.locator('main [role=status]')).toHaveText(t(
      'Twój adres e-mail został zweryfikowany.', 'Your e-mail has been verified.',
    ));
  } catch {
    throw new Error('The staging verification e-mail could not be confirmed. Check the staging Mailpit route and verification form.');
  }
  await signIn(screen, lang, player);
  await expect(screen).toHaveURL(new RegExp(`/${lang}/$`));
  check(await screen.goto(`/${lang}/account`), 200);
  await expect(screen).toHaveURL(new RegExp(`/${lang}/account$`));
});
