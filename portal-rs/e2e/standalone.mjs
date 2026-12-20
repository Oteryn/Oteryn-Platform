export const weeklyEmailTest = 'weekly-journal-email';

export function weeklyEmailDelivery() {
  const mode = process.env.OTERYN_JOURNAL_WEEKLY_EMAIL_DELIVERY;
  if (mode !== 'off' && mode !== 'smtp') {
    throw new Error('Set OTERYN_JOURNAL_WEEKLY_EMAIL_DELIVERY to "off" or "smtp" to match the isolated portal.');
  }
  return mode;
}

export default class StandaloneReporter {
  onBegin(_config, suite) {
    if (!suite.allTests().some(test => test.annotations.some(({type}) => type === weeklyEmailTest))) return;
    try {
      weeklyEmailDelivery();
    } catch (error) {
      this.invalidDelivery = true;
      console.error(error.message);
    }
  }

  onEnd() {
    if (this.invalidDelivery) return {status: 'failed'};
  }
}
