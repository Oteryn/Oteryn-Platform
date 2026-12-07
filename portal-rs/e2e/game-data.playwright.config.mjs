import { defineConfig } from '@playwright/test';
import shared, { fullProjects } from './playwright.config.mjs';

export default defineConfig({
  ...shared,
  projects: fullProjects,
  testIgnore: [],
  testMatch: '**/game-data.spec.mjs',
  globalSetup: './game-data.setup.mjs',
});
