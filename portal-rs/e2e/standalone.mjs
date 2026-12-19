const mode = process.env.OTERYN_JOURNAL_WEEKLY_EMAIL_DELIVERY;
if (mode !== 'off' && mode !== 'smtp') {
  console.error('Set OTERYN_JOURNAL_WEEKLY_EMAIL_DELIVERY to "off" or "smtp" to match the isolated portal.');
  process.exitCode = 1;
}
