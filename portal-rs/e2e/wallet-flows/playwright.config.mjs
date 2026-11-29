import config from '../playwright.config.mjs';

export default {
  ...config,
  testDir: '.',
  testMatch: '*.spec.mjs',
  outputDir: '../test-results/wallet-flows',
  reporter: [['list'], ['json', { outputFile: 'test-results/wallet-flows/results.json' }]],
};
