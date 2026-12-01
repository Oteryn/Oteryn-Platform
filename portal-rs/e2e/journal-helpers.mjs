// local.mjs exports these effective server settings to Playwright.
const journalSourceConfigured = Boolean(process.env.PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY);
// These browser accounts lack an admitted G-9 stream.
export const missingJournalTargetStatus = journalSourceConfigured ? 404 : 503;
export const weeklyOptInStatus = process.env.OTERYN_JOURNAL_WEEKLY_EMAIL_DELIVERY === 'smtp' ? 204 : 503;
