import { defineConfig } from '@playwright/test';
import portal from '../playwright.config.mjs';

export default defineConfig({
  ...portal,
  testDir: '.',
  testMatch: '*.spec.mjs',
});
