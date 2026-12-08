import { defineConfig } from '@playwright/test';
import gameData from './game-data.playwright.config.mjs';

export default defineConfig({
  ...gameData,
  metadata: { ...gameData.metadata, qualifiedGameReads: true },
  testMatch: 'game-reads/*.spec.mjs',
});
