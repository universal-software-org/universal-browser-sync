import { defineConfig } from '@playwright/test';

export default defineConfig({
  testDir: 'e2e',
  // The store screenshots run on their own: `npm run store:screenshots`.
  testIgnore: process.env.UBS_STORE_SHOTS ? [] : ['store/**'],
  globalSetup: './e2e/global-setup.ts',
  timeout: 60_000,
  // Tests share one dev server but each uses its own browser profile and account.
  workers: 1,
});
