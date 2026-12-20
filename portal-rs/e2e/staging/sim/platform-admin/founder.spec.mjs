import { founder, test } from './helpers.mjs';

test('founder completes public password recovery', async ({ page, request }, info) => {
  await founder(page, request, info.project.metadata.lang);
});
